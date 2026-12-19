//! A namespace handle over a barrel reaches what the barrel re-exports.
//!
//! `import * as ui from './index'` then `ui.buildTab()` asks the barrel for a
//! name it declares nowhere: `export { buildTab } from './tabs'`,
//! `export { default as App } from './app'` and `export * from './filters'` all
//! publish it. A *named* import already followed that chain; the member of a
//! namespace handle asked the barrel's own declarations and found none, so every
//! call through a namespace over a barrel was lost (Orbit's
//! `typescript/gitlab_monolith_patterns`, `runProjectsNamespace`: 0 of 3).

use devmap_extract::extract_file;
use devmap_extract::model::{EdgeKind, Extraction};
use devmap_resolve::{ResolutionResult, Resolver};

fn resolve(files: &[(&str, &str)]) -> ResolutionResult {
    let extractions: Vec<Extraction> = files
        .iter()
        .map(|(path, body)| extract_file(path, body))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    resolver.resolve_all(&extractions).expect("resolution")
}

fn calls(result: &ResolutionResult, from: &str) -> Vec<String> {
    let mut found: Vec<String> = result
        .edges
        .iter()
        .filter(|edge| edge.edge_kind == EdgeKind::Calls && edge.source_symbol == from)
        .map(|edge| edge.target_symbol.clone())
        .collect();
    found.sort();
    found.dedup();
    found
}

const APP: &str = "export default function renderProjects(name) { return name; }\n";
const TABS: &str = "export function buildTab(name) { return name; }\n";
const FILTERS: &str = "export function normalizeSearch(term) { return term; }\n";
const BARREL: &str = "export { default as ProjectsApp } from './app';\n\
export { buildTab } from './tabs';\n\
export * from './filters';\n";
const CONSUMER: &str = "import * as ui from './components/index';\n\
export function run(term) {\n\
  return [ui.ProjectsApp(term), ui.buildTab(term), ui.normalizeSearch(term)];\n\
}\n";

#[test]
fn a_namespace_over_a_barrel_reaches_an_explicit_default_and_a_glob_re_export() {
    let result = resolve(&[
        ("components/app.ts", APP),
        ("components/tabs.ts", TABS),
        ("components/filters.ts", FILTERS),
        ("components/index.ts", BARREL),
        ("consumer.ts", CONSUMER),
    ]);
    assert_eq!(
        calls(&result, "consumer.ts::run"),
        [
            "components/app.ts::renderProjects",
            "components/filters.ts::normalizeSearch",
            "components/tabs.ts::buildTab",
        ],
        "{:?}",
        result.unresolved
    );
}

#[test]
fn a_name_the_barrel_does_not_publish_binds_nothing() {
    let result = resolve(&[
        ("components/tabs.ts", TABS),
        ("components/other.ts", "export function hidden() { return 1; }\n"),
        ("components/index.ts", "export { buildTab } from './tabs';\n"),
        (
            "consumer.ts",
            "import * as ui from './components/index';\nexport function run() { return ui.hidden(); }\n",
        ),
    ]);
    assert!(calls(&result, "consumer.ts::run").is_empty());
}

#[test]
fn a_name_two_globs_publish_from_different_files_is_ambiguous_not_arbitrary() {
    let result = resolve(&[
        ("c/a.ts", "export function dup() { return 'a'; }\n"),
        ("c/b.ts", "export function dup() { return 'b'; }\n"),
        ("c/index.ts", "export * from './a';\nexport * from './b';\n"),
        (
            "consumer.ts",
            "import * as ui from './c/index';\nexport function run() { return ui.dup(); }\n",
        ),
    ]);
    let found = calls(&result, "consumer.ts::run");
    assert!(
        found.len() != 1,
        "a name two modules publish has no single source, got {found:?}"
    );
}

#[test]
fn a_cycle_of_barrels_terminates_without_an_edge() {
    let result = resolve(&[
        ("c/a.ts", "export * from './b';\n"),
        ("c/b.ts", "export * from './a';\n"),
        (
            "consumer.ts",
            "import * as ui from './c/a';\nexport function run() { return ui.ghost(); }\n",
        ),
    ]);
    assert!(calls(&result, "consumer.ts::run").is_empty());
}

#[test]
fn a_renaming_re_export_binds_the_declared_name() {
    let result = resolve(&[
        ("c/impl.ts", "export function original() { return 1; }\n"),
        (
            "c/index.ts",
            "export { original as renamed } from './impl';\n",
        ),
        (
            "consumer.ts",
            "import * as ui from './c/index';\nexport function run() { return ui.renamed(); }\n",
        ),
    ]);
    assert_eq!(
        calls(&result, "consumer.ts::run"),
        ["c/impl.ts::original"],
        "{:?}",
        result.unresolved
    );
}

#[test]
fn a_two_hundred_deep_chain_of_barrels_terminates_and_never_binds_a_wrong_target() {
    // `b0` re-exports from `b1`, … , `b199` declares `leaf`. Whatever the hop
    // cap does, it must not bind another file's `leaf`, and must not hang.
    let mut files: Vec<(String, String)> = (0..199)
        .map(|n| {
            (
                format!("deep/b{n}.ts"),
                format!("export * from './b{}';\n", n + 1),
            )
        })
        .collect();
    files.push((
        "deep/b199.ts".to_string(),
        "export function leaf() { return 1; }\n".to_string(),
    ));
    files.push((
        "deep/decoy.ts".to_string(),
        "export function leaf() { return 2; }\n".to_string(),
    ));
    files.push((
        "consumer.ts".to_string(),
        "import * as ui from './deep/b0';\nexport function run() { return ui.leaf(); }\n"
            .to_string(),
    ));
    let borrowed: Vec<(&str, &str)> = files
        .iter()
        .map(|(path, body)| (path.as_str(), body.as_str()))
        .collect();
    let result = resolve(&borrowed);
    let found = calls(&result, "consumer.ts::run");
    assert!(
        found.is_empty() || found == ["deep/b199.ts::leaf"],
        "a deep chain binds the declaring file or nothing, got {found:?}"
    );
}

#[test]
fn a_type_handle_does_not_follow_the_re_exports_of_its_file() {
    // `Stmt::Query(_)` names a variant of the imported enum. The enum's file
    // also publishes an unrelated `Query` struct through a glob, and the
    // member lookup must not bind the variant to it; a module handle's member
    // (`gql::build()`) is bound through the same glob.
    let result = resolve(&[
        (
            "src/gql.rs",
            "pub enum Stmt { Query(u8) }\npub use crate::dml::*;\n",
        ),
        (
            "src/dml.rs",
            "pub struct Query { pub n: u8 }\npub fn build() -> u8 { 1 }\n",
        ),
        (
            "src/lib.rs",
            "pub mod gql;\npub mod dml;\npub use gql::Stmt;\npub use dml::Query;\n",
        ),
        (
            "src/hub_user.rs",
            "use crate::Stmt;\npub fn pattern(s: Stmt) -> bool { matches!(s, Stmt::Query(_)) }\n",
        ),
        (
            "src/user.rs",
            "use crate::gql::Stmt;\nuse crate::gql;\n\
             pub fn pattern(s: Stmt) -> bool { matches!(s, Stmt::Query(_)) }\n\
             pub fn through_module() -> u8 { gql::build() }\n",
        ),
    ]);
    assert!(
        calls(&result, "src/user.rs::pattern").is_empty(),
        "{:?}",
        calls(&result, "src/user.rs::pattern")
    );
    assert!(
        calls(&result, "src/hub_user.rs::pattern").is_empty(),
        "an enum reached through a crate-root re-export: {:?}",
        calls(&result, "src/hub_user.rs::pattern")
    );
    assert_eq!(
        calls(&result, "src/user.rs::through_module"),
        ["src/dml.rs::build"],
        "{:?}",
        result.unresolved
    );
}

#[test]
fn multi_hop_namespace_barrels_and_workspace_subpath_exports_resolve_to_declaring_file() {
    let zod_pkg = devmap_extract::workspaces::parse_package_json(
        r#"{
            "name": "zod",
            "exports": {
                "./v4": {
                    "types": "./v4/index.d.cts",
                    "import": "./v4/index.js",
                    "require": "./v4/index.cjs"
                },
                "./v4/core": {
                    "types": "./v4/core/index.d.cts",
                    "import": "./v4/core/index.js",
                    "require": "./v4/core/index.cjs"
                }
            }
        }"#,
    )
    .unwrap();
    let root_pkg =
        devmap_extract::workspaces::parse_package_json(r#"{"workspaces": ["packages/*"]}"#)
            .unwrap();
    let linked = devmap_extract::workspaces::link_workspaces(&[
        ("package.json".into(), root_pkg),
        ("packages/zod/package.json".into(), zod_pkg),
    ]);
    let manifests = devmap_extract::ProjectManifests {
        ts_workspaces: linked.packages,
        ..devmap_extract::ProjectManifests::default()
    };

    let files = [
        (
            "packages/zod/src/v4/core/errors.ts",
            "export function flattenError(err: unknown) { return err; }\n",
        ),
        (
            "packages/zod/src/v4/core/util.ts",
            "export function cached(fn: unknown) { return fn; }\n",
        ),
        (
            "packages/zod/src/v4/core/index.ts",
            "export * from './errors.js';\nexport * as util from './util.js';\n",
        ),
        (
            "packages/zod/src/v4/classic/external.ts",
            "export * as core from '../core/index.js';\n",
        ),
        (
            "packages/zod/src/v4/index.ts",
            "export * as z from './classic/external.js';\nexport * from './classic/external.js';\n",
        ),
        (
            "packages/bench/consumer.ts",
            "import * as zStar from 'zod/v4';\n\
             import { z } from 'zod/v4';\n\
             import * as coreDirect from 'zod/v4/core';\n\
             export function run(err: unknown) {\n\
               zStar.core.flattenError(err);\n\
               z.core.flattenError(err);\n\
               z.core.util.cached(() => err);\n\
               coreDirect.flattenError(err);\n\
               coreDirect.util.cached(() => err);\n\
             }\n\
             export function shadowed(z: any, err: unknown) {\n\
               z.core.flattenError(err);\n\
             }\n",
        ),
    ];

    let extractions: Vec<Extraction> = files
        .iter()
        .map(|(path, body)| extract_file(path, body))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_project_manifests(&manifests);
    resolver.index_extractions(&extractions);
    let result = resolver.resolve_all(&extractions).expect("resolution");

    let run_calls: Vec<&str> = result
        .edges
        .iter()
        .filter(|edge| {
            edge.edge_kind == EdgeKind::Calls
                && edge.source_symbol == "packages/bench/consumer.ts::run"
        })
        .map(|edge| edge.target_symbol.as_str())
        .collect();
    assert_eq!(
        run_calls
            .iter()
            .filter(|&&t| t == "packages/zod/src/v4/core/errors.ts::flattenError")
            .count(),
        3,
        "zStar.core.flattenError, z.core.flattenError, and coreDirect.flattenError must all resolve: {run_calls:?}\nunresolved: {:?}",
        result.unresolved
    );
    assert_eq!(
        run_calls
            .iter()
            .filter(|&&t| t == "packages/zod/src/v4/core/util.ts::cached")
            .count(),
        2,
        "z.core.util.cached and coreDirect.util.cached must both resolve: {run_calls:?}\nunresolved: {:?}",
        result.unresolved
    );
    assert!(
        calls(&result, "packages/bench/consumer.ts::shadowed").is_empty(),
        "local parameter `z` must shadow the namespace import"
    );
}

#[test]
fn cyclic_namespace_barrels_terminate_without_an_edge() {
    let result = resolve(&[
        ("c/a.ts", "export * as b from './b';\n"),
        ("c/b.ts", "export * as a from './a';\n"),
        (
            "consumer.ts",
            "import * as ns from './c/a';\nexport function run() { return ns.b.a.b.ghost(); }\n",
        ),
    ]);
    assert!(calls(&result, "consumer.ts::run").is_empty());
}

