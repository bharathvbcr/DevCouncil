//! Integration tests for static Rust scope, Cargo manifest dependency,
//! generic nominal type, and constructor chain resolution.

use devmap_extract::model::EdgeKind;
use devmap_extract::{
    extract_file, ProjectManifests, RustCrateManifest, RustDependency, RustDependencyPath,
};
use devmap_resolve::Resolver;

fn resolve_with_manifests(
    files: &[(&str, &str)],
    rust_crates: Vec<RustCrateManifest>,
) -> Vec<(String, String)> {
    let extractions: Vec<_> = files
        .iter()
        .map(|(path, source)| extract_file(path, source))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_project_manifests(&ProjectManifests {
        rust_crates,
        ..ProjectManifests::default()
    });
    resolver.index_extractions(&extractions);
    let result = resolver.resolve_all(&extractions).unwrap();
    result
        .edges
        .iter()
        .filter(|edge| edge.edge_kind == EdgeKind::Calls)
        .map(|edge| (edge.source_symbol.clone(), edge.target_symbol.clone()))
        .collect()
}

fn has_call(edges: &[(String, String)], from: &str, to: &str) -> bool {
    edges.iter().any(|(src, dst)| src == from && dst == to)
}

#[test]
fn cross_crate_imported_and_qualified_multi_hit_receivers_pick_exact_impl() {
    let crate_a = "\
pub struct Client;
impl Client {
    pub fn new() -> Self { Client }
    pub fn send(&self) {}
}
";
    let crate_b = "\
pub struct Client;
impl Client {
    pub fn new() -> Self { Client }
    pub fn send(&self) {}
}
";
    let caller = "\
use crate_a::Client;

pub fn via_import(c: &Client) {
    c.send();
}

pub fn via_qualified_param(c: &crate_b::Client) {
    c.send();
}

pub fn via_qualified_ctor() {
    let c = crate_b::Client::new();
    c.send();
}
";
    let manifests = vec![
        RustCrateManifest {
            dir: "crates/crate_a".to_string(),
            names: vec!["crate_a".to_string()],
            ..RustCrateManifest::default()
        },
        RustCrateManifest {
            dir: "crates/crate_b".to_string(),
            names: vec!["crate_b".to_string()],
            ..RustCrateManifest::default()
        },
        RustCrateManifest {
            dir: "crates/app".to_string(),
            names: vec!["app".to_string()],
            dependencies: vec![
                RustDependency {
                    name: "crate_a".to_string(),
                    package: None,
                    unresolved_inherited: false,
                    path: Some(RustDependencyPath {
                        base: "crates/app".to_string(),
                        path: "../crate_a".to_string(),
                        inherited: false,
                    }),
                },
                RustDependency {
                    name: "crate_b".to_string(),
                    package: None,
                    unresolved_inherited: false,
                    path: Some(RustDependencyPath {
                        base: "crates/app".to_string(),
                        path: "../crate_b".to_string(),
                        inherited: false,
                    }),
                },
            ],
            ..RustCrateManifest::default()
        },
    ];
    let edges = resolve_with_manifests(
        &[
            ("crates/crate_a/src/lib.rs", crate_a),
            ("crates/crate_b/src/lib.rs", crate_b),
            ("crates/app/src/lib.rs", caller),
        ],
        manifests,
    );

    assert!(
        has_call(
            &edges,
            "crates/app/src/lib.rs::via_import",
            "crates/crate_a/src/lib.rs::Client.send"
        ),
        "imported Client should resolve to crate_a: {edges:?}"
    );
    assert!(
        !has_call(
            &edges,
            "crates/app/src/lib.rs::via_import",
            "crates/crate_b/src/lib.rs::Client.send"
        ),
        "imported Client must not bind crate_b: {edges:?}"
    );
    assert!(
        has_call(
            &edges,
            "crates/app/src/lib.rs::via_qualified_param",
            "crates/crate_b/src/lib.rs::Client.send"
        ),
        "qualified crate_b::Client param should resolve to crate_b: {edges:?}"
    );
    assert!(
        has_call(
            &edges,
            "crates/app/src/lib.rs::via_qualified_ctor",
            "crates/crate_b/src/lib.rs::Client.send"
        ),
        "qualified crate_b::Client::new() local should resolve to crate_b: {edges:?}"
    );
}

#[test]
fn cargo_package_rename_and_path_dependency_resolve_without_duplicate_poisoning() {
    let dep_real = "\
pub fn init() {}
";
    let decoy_log = "\
pub fn init() {}
";
    let dup_a = "\
pub fn ping() {}
";
    let dup_b = "\
pub fn ping() {}
";
    let app = "\
use log::init;

pub fn boot() {
    init();
    log::init();
    dup::ping();
    mystery::ping();
}
";
    let manifests = vec![
        RustCrateManifest {
            dir: "crates/dep".to_string(),
            names: vec!["dep".to_string()],
            ..RustCrateManifest::default()
        },
        RustCrateManifest {
            dir: "crates/log".to_string(),
            names: vec!["log".to_string()],
            ..RustCrateManifest::default()
        },
        RustCrateManifest {
            dir: "crates/dup_a".to_string(),
            names: vec!["dup".to_string()],
            ..RustCrateManifest::default()
        },
        RustCrateManifest {
            dir: "crates/dup_b".to_string(),
            names: vec!["dup".to_string()],
            ..RustCrateManifest::default()
        },
        RustCrateManifest {
            dir: "crates/app".to_string(),
            names: vec!["app".to_string()],
            dependencies: vec![
                RustDependency {
                    name: "log".to_string(),
                    package: Some("dep".to_string()),
                    unresolved_inherited: false,
                    path: Some(RustDependencyPath {
                        base: "crates/app".to_string(),
                        path: "../dep".to_string(),
                        inherited: false,
                    }),
                },
                RustDependency {
                    name: "dup".to_string(),
                    package: None,
                    unresolved_inherited: false,
                    path: Some(RustDependencyPath {
                        base: "crates/app".to_string(),
                        path: "../dup_a".to_string(),
                        inherited: false,
                    }),
                },
                RustDependency {
                    name: "mystery".to_string(),
                    package: None,
                    unresolved_inherited: true,
                    path: None,
                },
            ],
            ..RustCrateManifest::default()
        },
    ];
    let edges = resolve_with_manifests(
        &[
            ("crates/dep/src/lib.rs", dep_real),
            ("crates/log/src/lib.rs", decoy_log),
            ("crates/dup_a/src/lib.rs", dup_a),
            ("crates/dup_b/src/lib.rs", dup_b),
            ("crates/app/src/lib.rs", app),
        ],
        manifests,
    );

    assert!(
        has_call(
            &edges,
            "crates/app/src/lib.rs::boot",
            "crates/dep/src/lib.rs::init"
        ),
        "renamed Cargo dep `log = {{ package = \"dep\", path = \"../dep\" }}` should resolve to dep: {edges:?}"
    );
    assert!(
        !has_call(
            &edges,
            "crates/app/src/lib.rs::boot",
            "crates/log/src/lib.rs::init"
        ),
        "renamed Cargo dep must not bind decoy crate named `log`: {edges:?}"
    );
    assert!(
        has_call(
            &edges,
            "crates/app/src/lib.rs::boot",
            "crates/dup_a/src/lib.rs::ping"
        ),
        "local path dependency should disambiguate duplicate crate names: {edges:?}"
    );
    assert!(
        !has_call(
            &edges,
            "crates/app/src/lib.rs::boot",
            "crates/dup_b/src/lib.rs::ping"
        ),
        "local path dependency must not bind sibling duplicate crate: {edges:?}"
    );
}

#[test]
fn generic_nominal_receivers_resolve_without_unwrapping_container_wrappers() {
    let source = "\
use std::cell::RefCell;
use std::sync::{Arc, Mutex, RwLock};

pub struct Postgres;
pub struct Store<Db>(Db);
impl<Db> Store<Db> {
    pub fn query(&self) {}
}

pub struct Client<'a>(&'a str);
impl<'a> Client<'a> {
    pub fn send(&self) {}
}

pub struct Item;
impl Item {
    pub fn process(&self) {}
}

pub fn use_generics<'a>(
    store: Store<Postgres>,
    ref_store: &'a mut Store<Postgres>,
    arc_store: Arc<Store<Postgres>>,
    client: Client<'a>,
) {
    store.query();
    ref_store.query();
    arc_store.query();
    client.send();
}

pub fn container_wrappers_must_not_unwrap(
    items: Vec<Item>,
    opt: Option<Item>,
    res: Result<Item, ()>,
    mu: Mutex<Item>,
    rw: RwLock<Item>,
    rc: RefCell<Item>,
) {
    items.process();
    opt.process();
    res.process();
    mu.process();
    rw.process();
    rc.process();
}
";
    let edges = resolve_with_manifests(&[("src/lib.rs", source)], Vec::new());

    assert!(
        has_call(
            &edges,
            "src/lib.rs::use_generics",
            "src/lib.rs::Store.query"
        ),
        "Store<Postgres> should resolve Store.query: {edges:?}"
    );
    assert!(
        has_call(
            &edges,
            "src/lib.rs::use_generics",
            "src/lib.rs::Client.send"
        ),
        "Client<'a> should resolve Client.send: {edges:?}"
    );
    assert!(
        !has_call(
            &edges,
            "src/lib.rs::container_wrappers_must_not_unwrap",
            "src/lib.rs::Item.process"
        ),
        "container wrappers (Vec/Option/Result/Mutex/RwLock/RefCell) must never unwrap to T: {edges:?}"
    );
}

#[test]
fn constructor_chains_and_multi_hit_method_return_types_resolve_cleanly() {
    let crate_a = "\
pub struct Client;
impl Client {
    pub fn new() -> Self { Client }
    pub fn with_timeout(self) -> Self { self }
    pub fn send(&self) {}
}

pub struct Builder;
impl Builder {
    pub fn make(&self) -> Client { Client }
}
";
    let crate_b = "\
pub struct Client;
impl Client {
    pub fn new() -> Self { Client }
    pub fn send(&self) {}
}

pub struct Builder;
impl Builder {
    pub fn make(&self) -> Client { Client }
}
";
    let app = "\
use crate_a::{Builder, Client};

pub fn bare_ctor_chain() {
    Client::new().with_timeout().send();
}

pub fn qualified_ctor_chain() {
    crate_b::Client::new().send();
}

pub fn multi_hit_return_chain(b: &Builder) {
    b.make().send();
}

pub fn unknown_path_chain() {
    unknown::path::thing().send();
}
";
    let manifests = vec![
        RustCrateManifest {
            dir: "crates/crate_a".to_string(),
            names: vec!["crate_a".to_string()],
            ..RustCrateManifest::default()
        },
        RustCrateManifest {
            dir: "crates/crate_b".to_string(),
            names: vec!["crate_b".to_string()],
            ..RustCrateManifest::default()
        },
        RustCrateManifest {
            dir: "crates/app".to_string(),
            names: vec!["app".to_string()],
            dependencies: vec![
                RustDependency {
                    name: "crate_a".to_string(),
                    package: None,
                    unresolved_inherited: false,
                    path: Some(RustDependencyPath {
                        base: "crates/app".to_string(),
                        path: "../crate_a".to_string(),
                        inherited: false,
                    }),
                },
                RustDependency {
                    name: "crate_b".to_string(),
                    package: None,
                    unresolved_inherited: false,
                    path: Some(RustDependencyPath {
                        base: "crates/app".to_string(),
                        path: "../crate_b".to_string(),
                        inherited: false,
                    }),
                },
            ],
            ..RustCrateManifest::default()
        },
    ];
    let edges = resolve_with_manifests(
        &[
            ("crates/crate_a/src/lib.rs", crate_a),
            ("crates/crate_b/src/lib.rs", crate_b),
            ("crates/app/src/lib.rs", app),
        ],
        manifests,
    );

    assert!(
        has_call(
            &edges,
            "crates/app/src/lib.rs::bare_ctor_chain",
            "crates/crate_a/src/lib.rs::Client.new"
        ),
        "Client::new() should resolve to crate_a::Client.new: {edges:?}"
    );
    assert!(
        has_call(
            &edges,
            "crates/app/src/lib.rs::bare_ctor_chain",
            "crates/crate_a/src/lib.rs::Client.with_timeout"
        ),
        "Client::new().with_timeout() should resolve: {edges:?}"
    );
    assert!(
        has_call(
            &edges,
            "crates/app/src/lib.rs::bare_ctor_chain",
            "crates/crate_a/src/lib.rs::Client.send"
        ),
        "Client::new().with_timeout().send() should resolve to crate_a::Client.send: {edges:?}"
    );
    assert!(
        has_call(
            &edges,
            "crates/app/src/lib.rs::qualified_ctor_chain",
            "crates/crate_b/src/lib.rs::Client.new"
        ) && has_call(
            &edges,
            "crates/app/src/lib.rs::qualified_ctor_chain",
            "crates/crate_b/src/lib.rs::Client.send"
        ),
        "crate_b::Client::new().send() should resolve both calls to crate_b: {edges:?}"
    );
    assert!(
        has_call(
            &edges,
            "crates/app/src/lib.rs::multi_hit_return_chain",
            "crates/crate_a/src/lib.rs::Builder.make"
        ),
        "multi-hit Builder::make should resolve to crate_a: {edges:?}"
    );
    assert!(
        !has_call(
            &edges,
            "crates/app/src/lib.rs::unknown_path_chain",
            "crates/crate_a/src/lib.rs::Client.send"
        ) && !has_call(
            &edges,
            "crates/app/src/lib.rs::unknown_path_chain",
            "crates/crate_b/src/lib.rs::Client.send"
        ),
        "arbitrary unknown path chain must abstain: {edges:?}"
    );
}

/// `pub use proc_kit as subprocess;` makes `app::subprocess::Captured` the other
/// crate's type, and `http::Response` stays outside the repository.
#[test]
fn a_return_type_path_follows_a_reexported_crate_and_stops_at_an_external_one() {
    let krate = |name: &str| RustCrateManifest {
        dir: format!("crates/{name}"),
        names: vec![name.to_string()],
        ..RustCrateManifest::default()
    };
    let edges = resolve_with_manifests(
        &[
            (
                "crates/proc_kit/src/lib.rs",
                "\
pub struct Captured<T>(T);
impl<T> Captured<T> { pub fn code(&self) {} }
pub struct Response<T>(T);
impl<T> Response<T> { pub fn status(&self) {} }
",
            ),
            (
                "crates/app/src/lib.rs",
                "pub use proc_kit as subprocess;\npub fn go() {}\n",
            ),
            (
                "crates/app/tests/run.rs",
                "\
fn run() -> app::subprocess::Captured<u8> { todo!() }
fn fetch() -> http::Response<u8> { todo!() }
fn uses_run() { let done = run(); done.code(); }
fn uses_fetch() { let got = fetch(); got.status(); }
",
            ),
        ],
        vec![krate("proc_kit"), krate("app")],
    );
    assert!(
        has_call(
            &edges,
            "crates/app/tests/run.rs::uses_run",
            "crates/proc_kit/src/lib.rs::Captured.code"
        ),
        "{edges:?}"
    );
    assert!(
        !has_call(
            &edges,
            "crates/app/tests/run.rs::uses_fetch",
            "crates/proc_kit/src/lib.rs::Response.status"
        ),
        "{edges:?}"
    );
}
