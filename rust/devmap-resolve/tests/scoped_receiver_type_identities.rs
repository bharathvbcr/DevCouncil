//! Regression tests for canonical scope-resolved receiver type identities in
//! Rust and JS/TS.
//!
//! Verifies that:
//! - Independent Rust crates without a Cargo dependency never hijack each
//!   other's receiver types (`Request.body` false `ReceiverType` edge) or
//!   trigger false `unresolved_member` diagnostics (`Tree.root_node`).
//! - Rust crates WITH a direct or transitive Cargo dependency resolve visible
//!   types and methods accurately.
//! - Unimported classic JS vendor bundles (`vendor/bundle.global.js::class $`)
//!   never hijack TypeScript module receivers (`web/app.ts::run` calling
//!   `$.emit` or `$.click`).
//! - TypeScript barrel re-exports resolve canonical class identities and
//!   methods accurately.

use devmap_extract::gomod::parse_cargo_manifest;
use devmap_extract::model::EdgeKind;
use devmap_extract::{extract_file, ProjectManifests, RustCrateManifest};
use devmap_resolve::model::{Resolution, ResolutionResult, UnresolvedClass};
use devmap_resolve::Resolver;

fn resolve_workspace(
    files: &[(&str, &str)],
    rust_crates: Vec<RustCrateManifest>,
) -> ResolutionResult {
    let extractions: Vec<_> = files
        .iter()
        .map(|(path, source)| extract_file(path, source))
        .collect();
    let mut resolver = Resolver::new();
    if !rust_crates.is_empty() {
        resolver.index_project_manifests(&ProjectManifests {
            rust_crates,
            ..ProjectManifests::default()
        });
    }
    resolver.index_extractions(&extractions);
    resolver.resolve_all(&extractions).expect("resolution")
}

fn manifest(dir: &str, toml: &str) -> RustCrateManifest {
    parse_cargo_manifest(dir, toml)
        .expect("valid Cargo.toml")
        .package
        .expect("package manifest")
}

#[test]
fn unrelated_rust_crates_do_not_hijack_receiver_methods_or_emit_unresolved_member() {
    let crate_a = manifest(
        "crate_a",
        r#"
[package]
name = "crate_a"
version = "0.1.0"
"#,
    );
    let crate_b = manifest(
        "crate_b",
        r#"
[package]
name = "crate_b"
version = "0.1.0"
"#,
    );

    let result = resolve_workspace(
        &[
            (
                "crate_a/src/lib.rs",
                r#"
pub struct Request;
impl Request {
    pub fn body(&self) {}
}
"#,
            ),
            (
                "crate_a/tests/t.rs",
                r#"
struct Tree {}
"#,
            ),
            (
                "crate_b/src/lib.rs",
                r#"
pub fn handle(req: &Request, tree: &Tree) {
    req.body();
    tree.root_node();
}
"#,
            ),
        ],
        vec![crate_a, crate_b],
    );

    let false_body_edges: Vec<_> = result
        .edges
        .iter()
        .filter(|e| {
            e.edge_kind == EdgeKind::Calls
                && e.source_symbol == "crate_b/src/lib.rs::handle"
                && e.target_symbol == "crate_a/src/lib.rs::Request.body"
        })
        .collect();
    assert!(
        false_body_edges.is_empty(),
        "expected no cross-crate ReceiverType edge without Cargo dependency, got: {false_body_edges:?}"
    );

    let false_tree_unresolved_member: Vec<_> = result
        .unresolved
        .iter()
        .filter(|u| {
            u.source_file == "crate_b/src/lib.rs"
                && u.callee_name == "root_node"
                && u.class == UnresolvedClass::UnresolvedMember
        })
        .collect();
    assert!(
        false_tree_unresolved_member.is_empty(),
        "expected no unresolved_member for unrelated crate's Tree, got: {false_tree_unresolved_member:?}"
    );
}

#[test]
fn cargo_dependency_rust_crate_resolves_imported_receiver_method() {
    let crate_a = manifest(
        "crate_a",
        r#"
[package]
name = "crate_a"
version = "0.1.0"
"#,
    );
    let crate_b = manifest(
        "crate_b",
        r#"
[package]
name = "crate_b"
version = "0.1.0"

[dependencies]
crate_a = { path = "../crate_a" }
"#,
    );

    let result = resolve_workspace(
        &[
            (
                "crate_a/src/lib.rs",
                r#"
pub struct Request;
impl Request {
    pub fn body(&self) {}
}
"#,
            ),
            (
                "crate_b/src/lib.rs",
                r#"
use crate_a::Request;

pub fn handle(req: &Request) {
    req.body();
}
"#,
            ),
        ],
        vec![crate_a, crate_b],
    );

    let body_edges: Vec<_> = result
        .edges
        .iter()
        .filter(|e| {
            e.edge_kind == EdgeKind::Calls
                && e.source_symbol == "crate_b/src/lib.rs::handle"
                && e.target_symbol == "crate_a/src/lib.rs::Request.body"
                && matches!(
                    e.resolution.as_deref(),
                    Some(Resolution::ReceiverType { .. })
                )
        })
        .collect();
    assert_eq!(
        body_edges.len(),
        1,
        "expected Cargo dependency Request.body to resolve, edges={:?}, unresolved={:?}",
        result.edges,
        result.unresolved
    );
}

#[test]
fn unimported_js_vendor_bundle_does_not_hijack_ts_module_receivers() {
    let result = resolve_workspace(
        &[
            (
                "vendor/bundle.global.js",
                r#"
class $ {
    emit() {}
}
"#,
            ),
            (
                "web/app.ts",
                r#"
export function run() {
    const el = $('div');
    el.emit();
    el.click();
}
"#,
            ),
        ],
        vec![],
    );

    let false_emit_edges: Vec<_> = result
        .edges
        .iter()
        .filter(|e| {
            e.edge_kind == EdgeKind::Calls
                && e.source_symbol == "web/app.ts::run"
                && e.target_symbol == "vendor/bundle.global.js::$.emit"
        })
        .collect();
    assert!(
        false_emit_edges.is_empty(),
        "expected no ReceiverType edge to unimported vendor bundle $.emit, got: {false_emit_edges:?}"
    );

    let false_click_unresolved_member: Vec<_> = result
        .unresolved
        .iter()
        .filter(|u| {
            u.source_file == "web/app.ts"
                && u.callee_name == "click"
                && u.class == UnresolvedClass::UnresolvedMember
        })
        .collect();
    assert!(
        false_click_unresolved_member.is_empty(),
        "expected no unresolved_member for unimported vendor bundle $.click, got: {false_click_unresolved_member:?}"
    );
}

#[test]
fn ts_barrel_reexported_class_resolves_method_via_export_graph() {
    let result = resolve_workspace(
        &[
            (
                "vendor/bundle.global.js",
                r#"
class Widget {
    render() {}
}
"#,
            ),
            (
                "web/lib/widget.ts",
                r#"
export class Widget {
    render() {}
}
"#,
            ),
            (
                "web/lib/index.ts",
                r#"
export { Widget } from './widget';
"#,
            ),
            (
                "web/app.ts",
                r#"
import { Widget } from './lib';

export function run(w: Widget) {
    w.render();
}
"#,
            ),
        ],
        vec![],
    );

    let render_edges: Vec<_> = result
        .edges
        .iter()
        .filter(|e| {
            e.edge_kind == EdgeKind::Calls
                && e.source_symbol == "web/app.ts::run"
                && e.target_symbol == "web/lib/widget.ts::Widget.render"
        })
        .collect();
    assert_eq!(
        render_edges.len(),
        1,
        "expected barrel-imported Widget.render to resolve to web/lib/widget.ts, edges={:?}, unresolved={:?}",
        result.edges,
        result.unresolved
    );
}

#[test]
fn transitive_cargo_dependency_resolves_reexported_receiver_method() {
    let rust_crates = vec![
        manifest(
            "crate_a",
            "[package]\nname = \"crate_a\"\nversion = \"0.1.0\"\n",
        ),
        manifest(
            "crate_b",
            "[package]\nname = \"crate_b\"\nversion = \"0.1.0\"\n[dependencies]\ncrate_a = { path = \"../crate_a\" }\n",
        ),
        manifest(
            "crate_c",
            "[package]\nname = \"crate_c\"\nversion = \"0.1.0\"\n[dependencies]\ncrate_b = { path = \"../crate_b\" }\n",
        ),
    ];
    let project_manifests = ProjectManifests {
        rust_crates,
        ..ProjectManifests::default()
    };

    let files = [
        (
            "crate_a/src/lib.rs",
            r#"
pub struct Request;
impl Request {
    pub fn body(&self) {}
}
"#,
        ),
        (
            "crate_b/src/lib.rs",
            r#"
pub use crate_a::Request;
"#,
        ),
        (
            "crate_c/src/lib.rs",
            r#"
use crate_b::Request;

pub fn handle(req: &Request) {
    req.body();
}
"#,
        ),
    ];

    let extractions: Vec<_> = files
        .iter()
        .map(|(path, src)| extract_file(path, src))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_project_manifests(&project_manifests);
    resolver.index_extractions(&extractions);
    let cold = resolver.resolve_all(&extractions).expect("cold resolution");

    let snap = resolver.to_snapshot_bytes().expect("snapshot bytes");
    assert_eq!(&snap[..8], b"DMRSLV07");
    let loaded = Resolver::from_snapshot_bytes(&snap, &project_manifests).expect("load snapshot");
    let warm = loaded.resolve_all(&extractions).expect("warm resolution");

    for (label, result) in [("cold", &cold), ("warm_snapshot", &warm)] {
        let body_edges: Vec<_> = result
            .edges
            .iter()
            .filter(|e| {
                e.edge_kind == EdgeKind::Calls
                    && e.source_symbol == "crate_c/src/lib.rs::handle"
                    && e.target_symbol == "crate_a/src/lib.rs::Request.body"
                    && matches!(
                        e.resolution.as_deref(),
                        Some(Resolution::ReceiverType { .. })
                    )
            })
            .collect();
        assert_eq!(
            body_edges.len(),
            1,
            "{label}: expected transitive Cargo dependency Request.body to resolve, edges={:?}, unresolved={:?}",
            result.edges,
            result.unresolved
        );
    }
}
