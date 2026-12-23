//! TypeScript's core shapes, each pinned beside its adversarial twin: class and
//! object-literal members as symbols, lexical `this`, re-export forms, lazy and
//! dynamic imports, NodeNext specifiers, npm namesakes, and workspace packages.
//!
//! Every positive case has a negative one, because each rule here widens what
//! binds and the cost of a rule that over-reaches is a confident wrong edge.

use devmap_extract::extract_file;
use devmap_extract::model::{EdgeKind, Extraction};
use devmap_extract::workspaces::WorkspacePackage;
use devmap_extract::ProjectManifests;
use devmap_resolve::{ResolutionResult, Resolver};

fn resolve_with(files: &[(&str, &str)], manifests: Option<ProjectManifests>) -> ResolutionResult {
    let extractions: Vec<Extraction> = files
        .iter()
        .map(|(path, body)| extract_file(path, body))
        .collect();
    let mut resolver = Resolver::new();
    if let Some(manifests) = &manifests {
        resolver.index_project_manifests(manifests);
    }
    resolver.index_extractions(&extractions);
    resolver.resolve_all(&extractions).expect("resolution")
}

fn resolve(files: &[(&str, &str)]) -> ResolutionResult {
    resolve_with(files, None)
}

fn calls(result: &ResolutionResult, from: &str) -> Vec<(String, String)> {
    let mut found: Vec<(String, String)> = result
        .edges
        .iter()
        .filter(|edge| edge.source_symbol == from && edge.edge_kind == EdgeKind::Calls)
        .map(|edge| {
            (
                edge.target_symbol.clone(),
                edge.resolution
                    .as_ref()
                    .map(|resolution| resolution.kind().label())
                    .unwrap_or("none")
                    .to_string(),
            )
        })
        .collect();
    found.sort();
    found
}

fn targets(result: &ResolutionResult, from: &str) -> Vec<String> {
    calls(result, from).into_iter().map(|(t, _)| t).collect()
}

fn unresolved_class(result: &ResolutionResult, from: &str, name: &str) -> Vec<String> {
    result
        .unresolved
        .iter()
        .filter(|row| row.source_symbol == from && row.callee_name == name)
        .map(|row| row.class.label().to_string())
        .collect()
}

#[test]
fn a_class_field_arrow_is_a_method_and_attributes_its_own_calls() {
    let result = resolve(&[(
        "s.ts",
        "export class C {\n  get(k: string) { return k; }\n  handle = (k: string) => this.get(k);\n}\n\
         export function run() { return new C().handle('x'); }\n",
    )]);
    assert_eq!(targets(&result, "s.ts::C.handle"), ["s.ts::C.get"]);
    assert!(targets(&result, "s.ts::run").contains(&"s.ts::C.handle".to_string()));
}

#[test]
fn an_object_literal_member_is_qualified_by_its_object() {
    let result = resolve(&[(
        "s.ts",
        "export const svc = {\n  fetchOne(id: string) { return helper(id); },\n  remove: (id: string) => helper(id),\n};\n\
         function helper(id: string) { return id; }\n\
         export function use() { return svc.fetchOne('1') + svc.remove('2'); }\n",
    )]);
    assert_eq!(targets(&result, "s.ts::svc.fetchOne"), ["s.ts::helper"]);
    assert_eq!(targets(&result, "s.ts::svc.remove"), ["s.ts::helper"]);
    let from_use = targets(&result, "s.ts::use");
    assert!(
        from_use.contains(&"s.ts::svc.fetchOne".to_string()),
        "{from_use:?}"
    );
    assert!(
        from_use.contains(&"s.ts::svc.remove".to_string()),
        "{from_use:?}"
    );
}

#[test]
fn an_object_literal_that_is_not_a_module_const_names_no_owner() {
    // Passed as an argument, the object has no name a call could spell.
    let result = resolve(&[(
        "s.ts",
        "export function make() { return register({ run() { helper(); } }); }\nfunction helper() {}\n",
    )]);
    assert!(
        result
            .edges
            .iter()
            .all(|edge| !edge.target_symbol.contains("register.")),
        "no member symbol is invented for an anonymous object"
    );
}

#[test]
fn this_in_an_arrow_nested_in_a_method_is_the_class_but_not_in_a_function() {
    let result = resolve(&[(
        "g.ts",
        "export class G {\n  build(p: string) { return p; }\n  open() {\n    const arrow = () => { this.build('a'); };\n    function own() { this.build('b'); }\n    arrow(); own();\n  }\n}\n",
    )]);
    assert_eq!(targets(&result, "g.ts::G.open.arrow"), ["g.ts::G.build"]);
    // A `function` has a `this` of its own: nothing is claimed for it.
    assert!(targets(&result, "g.ts::G.open.own").is_empty());
    assert!(!unresolved_class(&result, "g.ts::G.open.own", "build").is_empty());
}

#[test]
fn an_import_then_export_list_republishes_the_imported_binding() {
    let result = resolve(&[
        ("store.ts", "export function useWorkspace() { return 1; }\n"),
        (
            "view.ts",
            "import { useWorkspace } from './store';\nexport { useWorkspace };\n",
        ),
        (
            "user.ts",
            "import { useWorkspace } from './view';\nexport function go() { return useWorkspace(); }\n",
        ),
    ]);
    assert_eq!(targets(&result, "user.ts::go"), ["store.ts::useWorkspace"]);
}

#[test]
fn a_default_import_binds_whatever_the_module_published_not_a_symbol_of_the_importers_name() {
    let result = resolve(&[
        (
            "card.tsx",
            "import { memo } from 'react';\nfunction Card() { return 1; }\nexport default memo(Card);\n",
        ),
        (
            "index.ts",
            "export { default as Tile } from './card';\nexport { default } from './card';\n",
        ),
        (
            "use.tsx",
            "import Anything, { Tile } from './index';\nimport Direct from './card';\n\
             export function Page() { return [Anything(), Tile(), Direct()]; }\n",
        ),
    ]);
    let found = targets(&result, "use.tsx::Page");
    assert_eq!(
        found.iter().filter(|t| *t == "card.tsx::Card").count(),
        3,
        "all three spellings reach Card: {found:?}"
    );
}

#[test]
fn a_default_import_of_an_unwrapped_hoc_is_not_looked_through() {
    let result = resolve(&[
        (
            "card.tsx",
            "function Card() { return 1; }\nexport default connect(Card);\n",
        ),
        (
            "use.tsx",
            "import Thing from './card';\nexport function Page() { return Thing(); }\n",
        ),
    ]);
    assert!(
        !targets(&result, "use.tsx::Page").contains(&"card.tsx::Card".to_string()),
        "connect(Card) returns something else; Card is not the default"
    );
}

#[test]
fn lazy_and_awaited_imports_bind_the_module_they_load() {
    let result = resolve(&[
        ("pages/about.tsx", "export default function AboutPage() { return 1; }\n"),
        ("heavy.ts", "export function compute() { return 2; }\n"),
        (
            "app.tsx",
            "import { lazy } from 'react';\nconst About = lazy(() => import('./pages/about'));\n\
             export async function run() { const m = await import('./heavy'); return m.compute(); }\n\
             export function App() { return <About />; }\n",
        ),
    ]);
    assert_eq!(
        targets(&result, "app.tsx::App"),
        ["pages/about.tsx::AboutPage"]
    );
    assert_eq!(targets(&result, "app.tsx::run"), ["heavy.ts::compute"]);
}

#[test]
fn a_dynamic_import_handle_does_not_bind_a_member_it_never_loaded() {
    let result = resolve(&[
        ("heavy.ts", "export function compute() { return 2; }\n"),
        (
            "app.ts",
            "export async function run() { const m = await import('./heavy'); return m.absent(); }\n",
        ),
    ]);
    assert!(targets(&result, "app.ts::run").is_empty());
}

#[test]
fn a_nodenext_js_specifier_names_the_ts_source_and_a_missing_one_names_nothing() {
    let result = resolve(&[
        ("a.ts", "export function f() { return 1; }\n"),
        (
            "b.ts",
            "import { f } from './a.js';\nimport { g } from './nope.js';\n\
             export function use() { f(); g(); }\n",
        ),
    ]);
    let found = calls(&result, "b.ts::use");
    assert!(
        found.contains(&("a.ts::f".to_string(), "ImportScoped".to_string())),
        "{found:?}"
    );
    assert!(found.iter().all(|(t, _)| t != "nope.ts::g"));
}

#[test]
fn an_npm_import_never_binds_to_a_repository_namesake() {
    let result = resolve(&[
        ("lib/format.ts", "export function formatTitle() { return 1; }\n"),
        (
            "use.ts",
            "import { formatTitle } from 'some-npm-lib';\nexport function f() { return formatTitle('y'); }\n",
        ),
    ]);
    assert!(
        targets(&result, "use.ts::f").is_empty(),
        "{:?}",
        calls(&result, "use.ts::f")
    );
    assert_eq!(
        unresolved_class(&result, "use.ts::f", "formatTitle"),
        ["external"]
    );
}

#[test]
fn an_import_that_resolves_to_no_file_is_unresolved_not_global() {
    let result = resolve(&[
        ("lib/casefile.ts", "export function caseHelper() { return 1; }\n"),
        (
            "use.ts",
            "import { caseHelper } from '../lib/CaseFile';\nexport function f() { return caseHelper(); }\n",
        ),
    ]);
    assert!(targets(&result, "use.ts::f").is_empty());
    assert_eq!(
        unresolved_class(&result, "use.ts::f", "caseHelper"),
        ["unresolved"]
    );
}

#[test]
fn a_name_the_file_does_not_import_still_resolves_at_the_global_tier() {
    // The gate is the import statement, not the name: a bare call with no
    // import evidence keeps the answer it always had.
    let result = resolve(&[
        (
            "lib/format.ts",
            "export function formatTitle() { return 1; }\n",
        ),
        (
            "use.ts",
            "export function f() { return formatTitle('y'); }\n",
        ),
    ]);
    assert_eq!(
        targets(&result, "use.ts::f"),
        ["lib/format.ts::formatTitle"]
    );
}

fn workspace(name: &str, dir: &str, entries: &[&str]) -> WorkspacePackage {
    WorkspacePackage {
        name: name.to_string(),
        dir: dir.to_string(),
        entries: entries.iter().map(|e| e.to_string()).collect(),
        ..WorkspacePackage::default()
    }
}

#[test]
fn a_workspace_package_resolves_to_its_source_entry_and_subpaths() {
    let manifests = ProjectManifests {
        ts_workspaces: vec![
            workspace("@acme/shared", "packages/shared", &["dist/index.js"]),
            workspace("@acme/shared-ui", "packages/ui", &[]),
        ],
        ..ProjectManifests::default()
    };
    let result = resolve_with(
        &[
            ("packages/shared/src/index.ts", "export function sharedFormat() { return 1; }\n"),
            ("packages/shared/src/util.ts", "export function helper() { return 1; }\n"),
            ("packages/ui/src/index.ts", "export function button() { return 1; }\n"),
            (
                "apps/web/src/use.ts",
                "import { sharedFormat } from '@acme/shared';\nimport { helper } from '@acme/shared/util';\n\
                 import { button } from '@acme/shared-ui';\nimport { gone } from '@acme/missing';\n\
                 export function f() { sharedFormat(); helper(); button(); gone(); }\n",
            ),
        ],
        Some(manifests),
    );
    let found = calls(&result, "apps/web/src/use.ts::f");
    for expected in [
        "packages/shared/src/index.ts::sharedFormat",
        "packages/shared/src/util.ts::helper",
        "packages/ui/src/index.ts::button",
    ] {
        assert!(
            found.contains(&(expected.to_string(), "ImportScoped".to_string())),
            "{expected} not ImportScoped: {found:?}"
        );
    }
    // The longest name wins: `@acme/shared-ui` is not `@acme/shared` + `-ui`.
    assert!(found
        .iter()
        .all(|(t, _)| !t.contains("shared/src/index.ts::button")));
    // An unlisted package is external, and nothing binds `gone`.
    assert_eq!(
        unresolved_class(&result, "apps/web/src/use.ts::f", "gone"),
        ["external"]
    );
}

#[test]
fn workspace_subpath_exports_and_namespace_barrel_reexports_bind_factory_calls() {
    let zod_pkg = devmap_extract::workspaces::parse_package_json(
        r#"{
            "name": "zod",
            "exports": {
                "./v4": {
                    "types": "./v4/index.d.ts",
                    "import": "./dist/v4/index.js"
                },
                "./v4/mini": {
                    "import": "./dist/esm/v4/mini/index.js"
                },
                "./*": {
                    "default": "./dist/*.js"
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
    let manifests = ProjectManifests {
        ts_workspaces: linked.packages,
        ..ProjectManifests::default()
    };

    let result = resolve_with(
        &[
            (
                "packages/zod/src/v4/classic/schemas.ts",
                "export function discriminatedUnion(key: string) { return key; }\n\
                 export function literal(val: string) { return val; }\n\
                 export const custom = (fn: unknown) => fn;\n",
            ),
            (
                "packages/zod/src/v4/classic/index.ts",
                "export * from './schemas.js';\n",
            ),
            (
                "packages/zod/src/v4/index.ts",
                "export * as z from './classic/index.js';\n\
                 export * from './classic/index.js';\n",
            ),
            (
                "packages/zod/src/v4/mini/schemas.ts",
                "export function miniLiteral(val: string) { return val; }\n",
            ),
            (
                "packages/zod/src/v4/mini/index.ts",
                "import * as mini from './schemas.js';\n\
                 export { mini };\n\
                 export * from './schemas.js';\n",
            ),
            (
                "packages/bench/use.ts",
                "import * as zStar from 'zod/v4';\n\
                 import { z } from 'zod/v4';\n\
                 import { mini } from 'zod/v4/mini';\n\
                 import { discriminatedUnion } from '../zod/src/v4/classic/schemas.js';\n\
                 export function run() {\n\
                   zStar.discriminatedUnion('kind');\n\
                   z.discriminatedUnion('kind');\n\
                   z.literal('ok');\n\
                   z.custom(() => true);\n\
                   mini.miniLiteral('m');\n\
                   discriminatedUnion('direct');\n\
                 }\n",
            ),
        ],
        Some(manifests),
    );

    let found = calls(&result, "packages/bench/use.ts::run");
    for expected in [
        "packages/zod/src/v4/classic/schemas.ts::discriminatedUnion",
        "packages/zod/src/v4/classic/schemas.ts::literal",
        "packages/zod/src/v4/classic/schemas.ts::custom",
        "packages/zod/src/v4/mini/schemas.ts::miniLiteral",
    ] {
        assert!(
            found.contains(&(expected.to_string(), "ImportScoped".to_string())),
            "{expected} not ImportScoped: {found:?}"
        );
    }
    assert_eq!(
        found
            .iter()
            .filter(|(t, _)| t == "packages/zod/src/v4/classic/schemas.ts::discriminatedUnion")
            .count(),
        3,
        "zStar.discriminatedUnion, z.discriminatedUnion, and direct ESM .js import should all bind: {found:?}"
    );
    assert!(
        result.unresolved.is_empty(),
        "no call in run() should remain unresolved: {:?}",
        result.unresolved
    );
}

#[test]
fn namespace_rooted_factory_chains_propagate_return_types_to_fluent_methods() {
    let zod_pkg = devmap_extract::workspaces::parse_package_json(
        r#"{
            "name": "zod",
            "exports": {
                "./v4": { "import": "./dist/v4/index.js" }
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
    let manifests = ProjectManifests {
        ts_workspaces: linked.packages,
        ..ProjectManifests::default()
    };

    let result = resolve_with(
        &[
            (
                "packages/zod/src/v4/classic/schemas.ts",
                "export class ZodString {\n\
                   trim(): ZodString { return this; }\n\
                   regex(re: RegExp): ZodString { return this; }\n\
                   superRefine(fn: unknown): ZodString { return this; }\n\
                 }\n\
                 export class ZodObject {\n\
                   partial(): ZodObject { return this; }\n\
                   keyof(): ZodObject { return this; }\n\
                 }\n\
                 export function string(): ZodString { return new ZodString(); }\n\
                 export const object = (): ZodObject => new ZodObject();\n",
            ),
            (
                "packages/zod/src/v4/classic/index.ts",
                "export * from './schemas.js';\n",
            ),
            (
                "packages/zod/src/v4/index.ts",
                "export * as z from './classic/index.js';\n",
            ),
            (
                "packages/bench/fluent.ts",
                "import { z } from 'zod/v4';\n\
                 export function validate() {\n\
                   z.string().regex(/^[a-z]+$/);\n\
                   z.string().trim().regex(/^[0-9]+$/);\n\
                   z.object().partial().keyof();\n\
                   const schema = z.string();\n\
                   schema.superRefine(() => {});\n\
                 }\n",
            ),
        ],
        Some(manifests),
    );

    let found = targets(&result, "packages/bench/fluent.ts::validate");
    for expected in [
        "packages/zod/src/v4/classic/schemas.ts::string",
        "packages/zod/src/v4/classic/schemas.ts::object",
        "packages/zod/src/v4/classic/schemas.ts::ZodString.regex",
        "packages/zod/src/v4/classic/schemas.ts::ZodString.trim",
        "packages/zod/src/v4/classic/schemas.ts::ZodString.superRefine",
        "packages/zod/src/v4/classic/schemas.ts::ZodObject.partial",
        "packages/zod/src/v4/classic/schemas.ts::ZodObject.keyof",
    ] {
        assert!(
            found.contains(&expected.to_string()),
            "{expected} not bound: {found:?}\nunresolved: {:?}",
            result.unresolved
        );
    }
    assert!(
        result
            .unresolved
            .iter()
            .filter(|row| row.source_symbol == "packages/bench/fluent.ts::validate")
            .count()
            == 0,
        "expected zero unresolved calls in validate(): {:?}",
        result.unresolved
    );
}

#[test]
fn typed_receiver_alloc_binds_and_ambiguous_untyped_receiver_abstains() {
    let result = resolve(&[
        (
            "packages/zod/src/v4/core/memoizer.ts",
            "export class Memoizer {\n\
               alloc(size: number): number { return size; }\n\
             }\n\
             export class OtherPool {\n\
               alloc(size: number): number { return size; }\n\
             }\n",
        ),
        (
            "packages/zod/src/v4/core/schemas.ts",
            "import { Memoizer } from './memoizer.js';\n\
             const memo = new Memoizer();\n\
             export function boundCall() {\n\
               return memo.alloc(16);\n\
             }\n\
             export function typedParam(m: Memoizer) {\n\
               return m.alloc(32);\n\
             }\n\
             export function ambiguousCall(unknownReceiver: any) {\n\
               return unknownReceiver.alloc(64);\n\
             }\n",
        ),
    ]);

    assert_eq!(
        targets(&result, "packages/zod/src/v4/core/schemas.ts::boundCall"),
        ["packages/zod/src/v4/core/memoizer.ts::Memoizer.alloc"]
    );
    assert_eq!(
        targets(&result, "packages/zod/src/v4/core/schemas.ts::typedParam"),
        ["packages/zod/src/v4/core/memoizer.ts::Memoizer.alloc"]
    );
    assert!(
        targets(
            &result,
            "packages/zod/src/v4/core/schemas.ts::ambiguousCall"
        )
        .is_empty(),
        "untyped receiver with two alloc methods must abstain"
    );
    assert!(
        !unresolved_class(
            &result,
            "packages/zod/src/v4/core/schemas.ts::ambiguousCall",
            "alloc"
        )
        .is_empty(),
        "ambiguous receiver call must stay in unresolved ledger"
    );
}

#[test]
fn circular_namespace_reexports_terminate_safely_without_binding() {
    let result = resolve(&[
        ("a.ts", "export { z } from './b.js';\n"),
        ("b.ts", "export { z } from './a.js';\n"),
        (
            "use.ts",
            "import { z } from './a.js';\nexport function run() { return z.foo(); }\n",
        ),
    ]);
    assert!(targets(&result, "use.ts::run").is_empty());
}

#[test]
fn export_graph_resolves_zod_subpaths_and_nested_namespace_barrels() {
    let zod_pkg = devmap_extract::workspaces::parse_package_json(
        r#"{
            "name": "zod",
            "exports": {
                "./v4": {
                    "types": "./v4/index.d.cts",
                    "import": "./v4/index.js"
                },
                "./v4/core": {
                    "types": "./v4/core/index.d.cts",
                    "import": "./v4/core/index.js"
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
    let manifests = ProjectManifests {
        ts_workspaces: linked.packages,
        ..ProjectManifests::default()
    };

    let result = resolve_with(
        &[
            (
                "packages/zod/src/v4/core/errors.ts",
                "export function flattenError(err: unknown) { return err; }\n",
            ),
            (
                "packages/zod/src/v4/core/index.ts",
                "export * from './errors.js';\n",
            ),
            (
                "packages/zod/src/v4/classic/external.ts",
                "export * as core from '../core/index.js';\n",
            ),
            (
                "packages/zod/src/v4/classic/index.ts",
                "export * from './external.js';\n",
            ),
            (
                "packages/zod/src/v4/index.ts",
                "export * as z from './classic/index.js';\nexport * from './classic/index.js';\n",
            ),
            (
                "packages/zod/src/v4/classic/tests/error-utils.test.ts",
                "import { z } from 'zod/v4';\n\
                 import * as zStar from 'zod/v4';\n\
                 import { flattenError as directFlatten } from 'zod/v4/core';\n\
                 import * as coreNs from 'zod/v4/core';\n\
                 export function check(e: unknown) {\n\
                   z.core.flattenError(e);\n\
                   zStar.z.core.flattenError(e);\n\
                   directFlatten(e);\n\
                   coreNs.flattenError(e);\n\
                 }\n",
            ),
        ],
        Some(manifests),
    );

    let found = calls(
        &result,
        "packages/zod/src/v4/classic/tests/error-utils.test.ts::check",
    );
    assert_eq!(
        found
            .iter()
            .filter(|(t, k)| {
                t == "packages/zod/src/v4/core/errors.ts::flattenError" && k == "ImportScoped"
            })
            .count(),
        4,
        "expected all 4 subpath and nested namespace barrel calls to resolve as ImportScoped: {found:?}\nunresolved: {:?}",
        result.unresolved
    );
    assert!(
        result
            .unresolved
            .iter()
            .filter(|row| row.kind == devmap_resolve::UnresolvedKind::Call)
            .count()
            == 0,
        "expected zero unresolved calls: {:?}",
        result.unresolved
    );
}

#[test]
fn export_graph_refuses_cyclic_ambiguous_and_shadowed_namespace_paths() {
    let result = resolve(&[
        ("cyc_a.ts", "export * as next from './cyc_b.js';\n"),
        ("cyc_b.ts", "export * as next from './cyc_a.js';\n"),
        (
            "left.ts",
            "export function flattenError(e: unknown) { return e; }\n",
        ),
        (
            "right.ts",
            "export function flattenError(e: unknown) { return e; }\n",
        ),
        (
            "ambig.ts",
            "export * from './left.js';\nexport * from './right.js';\n",
        ),
        (
            "barrel.ts",
            "export * as ambig from './ambig.js';\nexport * as ok from './left.js';\n",
        ),
        (
            "use.ts",
            "import * as cyc from './cyc_a.js';\n\
             import * as b from './barrel.js';\n\
             export function run(e: unknown) {\n\
               cyc.next.next.next.flattenError(e);\n\
               b.ambig.flattenError(e);\n\
             }\n\
             export function shadowed(e: unknown) {\n\
               const b = { ok: { flattenError: (_: unknown) => 0 } };\n\
               b.ok.flattenError(e);\n\
             }\n",
        ),
    ]);
    assert!(
        targets(&result, "use.ts::run").is_empty(),
        "cyclic and ambiguous namespace walks must abstain: {:?}",
        calls(&result, "use.ts::run")
    );
    assert!(
        !targets(&result, "use.ts::shadowed").contains(&"left.ts::flattenError".to_string()),
        "shadowed local binding must not walk imported namespace: {:?}",
        calls(&result, "use.ts::shadowed")
    );
}

#[test]
fn fluent_evaluator_resolves_multi_step_zod_builder_chains() {
    let zod_pkg = devmap_extract::workspaces::parse_package_json(
        r#"{
            "name": "zod",
            "exports": {
                "./v4": { "import": "./v4/index.js" }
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
    let manifests = ProjectManifests {
        ts_workspaces: linked.packages,
        ..ProjectManifests::default()
    };

    let result = resolve_with(
        &[
            (
                "packages/zod/src/v4/classic/schemas.ts",
                "export interface ZodType {\n\
                   nullable(): ZodNullable<this>;\n\
                   refine(fn: unknown): this;\n\
                   superRefine(fn: unknown): this;\n\
                 }\n\
                 export interface ZodNullable<T> extends ZodType {}\n\
                 export interface ZodString extends ZodType {\n\
                   min(n: number): this;\n\
                   max(n: number): this;\n\
                   regex(re: RegExp): this;\n\
                 }\n\
                 export interface ZodObject<T> extends ZodType {}\n\
                 export interface ZodFunction<Args, Out> {\n\
                   input(args: unknown): ZodFunction<Args, Out>;\n\
                   output(out: unknown): ZodFunction<Args, Out>;\n\
                 }\n\
                 export function string(): ZodString { return {} as ZodString; }\n\
                 export function object<T>(shape: T): ZodObject<T> { return {} as ZodObject<T>; }\n\
                 export function _function(): ZodFunction<unknown, unknown> { return {} as ZodFunction<unknown, unknown>; }\n\
                 export { _function as function };\n",
            ),
            (
                "packages/zod/src/v4/core/index.ts",
                "export { string } from '../classic/schemas.js';\n",
            ),
            (
                "packages/zod/src/v4/classic/external.ts",
                "export * as core from '../core/index.js';\nexport * from './schemas.js';\n",
            ),
            (
                "packages/zod/src/v4/classic/index.ts",
                "export * from './external.js';\n",
            ),
            (
                "packages/zod/src/v4/index.ts",
                "export * as z from './classic/index.js';\n",
            ),
            (
                "packages/bench/fluent_chains.ts",
                "import { z } from 'zod/v4';\n\
                 export function runString() {\n\
                   return z.string().min(1).max(5).regex(/^[a-z]+$/);\n\
                 }\n\
                 export function runObject() {\n\
                   return z.object({}).nullable().refine(() => true).superRefine(() => {});\n\
                 }\n\
                 export function runFunction() {\n\
                   return z.function().input([]).output(1);\n\
                 }\n\
                 export function runFunctionLocal() {\n\
                   const t2 = z.function().input([]);\n\
                   return t2.output(2);\n\
                 }\n\
                 export function runCoreString() {\n\
                   return z.core.string().min(1).max(5).regex(/^[0-9]+$/);\n\
                 }\n",
            ),
        ],
        Some(manifests),
    );

    let check = |fn_name: &str, expected: &[&str]| {
        let from = format!("packages/bench/fluent_chains.ts::{fn_name}");
        let found = targets(&result, &from);
        for sym in expected {
            assert!(
                found.contains(&sym.to_string()),
                "{from}: {sym} not bound: {found:?}\nunresolved: {:?}",
                result.unresolved
            );
        }
        assert!(
            result
                .unresolved
                .iter()
                .filter(|row| {
                    row.source_symbol == from && row.kind == devmap_resolve::UnresolvedKind::Call
                })
                .count()
                == 0,
            "{from}: expected zero unresolved calls: {:?}",
            result.unresolved
        );
    };

    check(
        "runString",
        &[
            "packages/zod/src/v4/classic/schemas.ts::string",
            "packages/zod/src/v4/classic/schemas.ts::ZodString.min",
            "packages/zod/src/v4/classic/schemas.ts::ZodString.max",
            "packages/zod/src/v4/classic/schemas.ts::ZodString.regex",
        ],
    );
    check(
        "runObject",
        &[
            "packages/zod/src/v4/classic/schemas.ts::object",
            "packages/zod/src/v4/classic/schemas.ts::ZodType.nullable",
            "packages/zod/src/v4/classic/schemas.ts::ZodType.refine",
            "packages/zod/src/v4/classic/schemas.ts::ZodType.superRefine",
        ],
    );
    check(
        "runFunction",
        &[
            "packages/zod/src/v4/classic/schemas.ts::_function",
            "packages/zod/src/v4/classic/schemas.ts::ZodFunction.input",
            "packages/zod/src/v4/classic/schemas.ts::ZodFunction.output",
        ],
    );
    check(
        "runFunctionLocal",
        &[
            "packages/zod/src/v4/classic/schemas.ts::_function",
            "packages/zod/src/v4/classic/schemas.ts::ZodFunction.input",
            "packages/zod/src/v4/classic/schemas.ts::ZodFunction.output",
        ],
    );
    check(
        "runCoreString",
        &[
            "packages/zod/src/v4/classic/schemas.ts::string",
            "packages/zod/src/v4/classic/schemas.ts::ZodString.min",
            "packages/zod/src/v4/classic/schemas.ts::ZodString.max",
            "packages/zod/src/v4/classic/schemas.ts::ZodString.regex",
        ],
    );
}

#[test]
fn fluent_evaluator_abstains_on_untyped_step_and_container_generics() {
    let result = resolve(&[
        (
            "schemas.ts",
            "export interface ZodString {\n\
               min(n: number): this;\n\
               regex(re: RegExp): this;\n\
             }\n\
             export function string(): ZodString { return {} as ZodString; }\n\
             export function makePromise(): Promise<ZodString> { return Promise.resolve({} as ZodString); }\n\
             export function makeArray(): Array<ZodString> { return []; }\n",
        ),
        (
            "use.ts",
            "import * as z from './schemas.js';\n\
             export function bad() {\n\
               (z.string() as any).missingStep().regex(/a/);\n\
               z.makePromise().regex(/b/);\n\
               z.makeArray().regex(/c/);\n\
             }\n",
        ),
    ]);
    let found = targets(&result, "use.ts::bad");
    assert!(
        !found.contains(&"schemas.ts::ZodString.regex".to_string()),
        "untyped step and container generics must not bind regex: {found:?}"
    );
}

#[test]
fn callable_constructor_factory_exports_resolve_same_file_and_cross_file_without_local_binding_miss(
) {
    let zod_pkg = devmap_extract::workspaces::parse_package_json(
        r#"{
            "name": "zod",
            "exports": {
                "./v4": { "import": "./v4/index.js" }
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
    let manifests = ProjectManifests {
        ts_workspaces: linked.packages,
        ..ProjectManifests::default()
    };

    let result = resolve_with(
        &[
            (
                "packages/zod/src/v4/core/core.ts",
                "export function $constructor<T>(name: string, init: (inst: T, def: unknown) => void): any { return init; }\n",
            ),
            (
                "packages/zod/src/v4/classic/schemas.ts",
                "import * as core from '../core/core.js';\n\
                 import { $constructor } from '../core/core.js';\n\
                 export interface ZodPreprocess { _def: unknown; }\n\
                 export const ZodPreprocess: any = /*@__PURE__*/ core.$constructor('ZodPreprocess', (inst: ZodPreprocess, def: unknown) => { inst._def = def; });\n\
                 export const ZodLiteral = $constructor('ZodLiteral', (inst: { value: unknown }, def: unknown) => { inst.value = def; });\n\
                 export function literal(val: unknown) {\n\
                   return ZodLiteral({ val });\n\
                 }\n",
            ),
            (
                "packages/zod/src/v4/classic/index.ts",
                "export * from './schemas.js';\n",
            ),
            (
                "packages/zod/src/v4/index.ts",
                "export * as z from './classic/index.js';\n",
            ),
            (
                "packages/zod/src/v4/classic/tests/preprocess.test.ts",
                "import { z } from 'zod/v4';\n\
                 export function run() {\n\
                   return new z.ZodPreprocess({});\n\
                 }\n",
            ),
        ],
        Some(manifests),
    );

    assert!(
        targets(&result, "packages/zod/src/v4/classic/schemas.ts::literal")
            .contains(&"packages/zod/src/v4/classic/schemas.ts::ZodLiteral".to_string()),
        "same-file ZodLiteral() should bind: {:?}\nunresolved: {:?}",
        calls(&result, "packages/zod/src/v4/classic/schemas.ts::literal"),
        result.unresolved
    );
    assert!(
        unresolved_class(
            &result,
            "packages/zod/src/v4/classic/schemas.ts::literal",
            "ZodLiteral"
        )
        .is_empty(),
        "ZodLiteral must not hit local_binding_miss: {:?}",
        result.unresolved
    );
    assert!(
        calls(
            &result,
            "packages/zod/src/v4/classic/tests/preprocess.test.ts::run"
        )
        .contains(&(
            "packages/zod/src/v4/classic/schemas.ts::ZodPreprocess".to_string(),
            "ImportScoped".to_string()
        )),
        "cross-file new z.ZodPreprocess() should bind as ImportScoped: {:?}\nunresolved: {:?}",
        calls(
            &result,
            "packages/zod/src/v4/classic/tests/preprocess.test.ts::run"
        ),
        result.unresolved
    );
}

#[test]
fn typed_receiver_takes_precedence_over_export_graph_lookup() {
    let result = resolve(&[
        (
            "ns_leaf.ts",
            "export function build(): string { return 'ns'; }\n",
        ),
        ("ns_root.ts", "export * as sub from './ns_leaf.js';\n"),
        (
            "typed.ts",
            "export class SubBuilder {\n\
               build(): string { return 'typed'; }\n\
             }\n\
             export class Holder {\n\
               sub!: SubBuilder;\n\
             }\n",
        ),
        (
            "use.ts",
            "import * as holder from './ns_root.js';\n\
             import { Holder } from './typed.js';\n\
             export function run(holder: Holder) {\n\
               return holder.sub.build();\n\
             }\n",
        ),
    ]);
    let found = targets(&result, "use.ts::run");
    assert!(
        found.contains(&"typed.ts::SubBuilder.build".to_string()),
        "typed receiver must win over export-graph lookup: {found:?}"
    );
    assert!(
        !found.contains(&"ns_leaf.ts::build".to_string()),
        "export-graph lookup must not preempt typed receiver: {found:?}"
    );
}

#[test]
fn plain_non_factory_const_binding_still_triggers_local_binding_miss() {
    let source = "function makeThing(name: string): any { return name; }\n\
         export const NotAFactory = makeThing('x');\n\
         export function use() {\n\
           const localFn = makeThing('y');\n\
           return localFn();\n\
         }\n";
    let ext = extract_file("s.ts", source);
    let sym = ext
        .symbols
        .iter()
        .find(|s| s.name == "NotAFactory")
        .expect("NotAFactory symbol");
    assert_eq!(
        sym.kind,
        devmap_extract::model::SymbolKind::Variable,
        "non-$constructor module const must remain a Variable, not a Function"
    );
    let result = resolve(&[("s.ts", source)]);
    assert_eq!(
        unresolved_class(&result, "s.ts::use", "localFn"),
        ["local_binding"],
        "non-$constructor local const binding must still report local_binding"
    );
}

#[test]
fn interface_with_non_callable_const_does_not_resolve_same_file_call_while_nested_fn_does() {
    let source = "export interface OnlyValue { x: number; }\n\
         export const OnlyValue = 42;\n\
         export function outer() {\n\
           function inner() { return 1; }\n\
           OnlyValue();\n\
           return inner();\n\
         }\n";
    let result = resolve(&[("s.ts", source)]);
    let targets = calls(&result, "s.ts::outer");
    assert!(
        !targets.iter().any(|(t, _)| t == "s.ts::OnlyValue"),
        "interface paired with a non-callable const must not resolve as a call target; got {targets:?}"
    );
    assert!(
        targets
            .iter()
            .any(|(t, rung)| t.ends_with("inner") && rung == "SameFile"),
        "nested same-file function with qualified identity must still resolve via SameFile; got {targets:?}"
    );
}

/// zod keeps two `ZodString`s: v3's class and v4's interface, whose methods sit
/// on a base interface. The value's type is the one its factory's file names.
#[test]
fn a_fluent_chain_uses_the_type_its_factory_declares_not_a_namesake() {
    let result = resolve(&[
        (
            "v3/types.ts",
            "export class ZodType { describe(): this { return this; } }\n\
             export class ZodString extends ZodType {\n\
               regex(r: RegExp): ZodString { return this; }\n\
               only3(): ZodString { return this; }\n\
             }\n\
             export function string(): ZodString { return new ZodString(); }\n",
        ),
        (
            "v4/schemas.ts",
            "export interface _ZodString { regex(r: RegExp): this; }\n\
             export interface ZodString extends _ZodString { email(): ZodString; }\n\
             export function string(): ZodString { return null as any; }\n",
        ),
        ("v4/index.ts", "export * from './schemas';\n"),
        (
            "use.ts",
            "import * as z from './v4/index';\nimport * as z3 from './v3/types';\n\
             export function four() { z.string().regex(/a/); }\n\
             export function chained() { z.string().email().regex(/a/); }\n\
             export function local() { const s = z.string(); s.regex(/a/); }\n\
             export function three() { z3.string().regex(/a/); }\n\
             export function absent() { z.string().only3(); }\n",
        ),
    ]);
    let regex4 = "v4/schemas.ts::_ZodString.regex".to_string();
    for caller in ["four", "chained", "local"] {
        let found = targets(&result, &format!("use.ts::{caller}"));
        assert!(found.contains(&regex4), "{caller}: {found:?}");
        assert!(
            found.iter().all(|target| !target.starts_with("v3/")),
            "{caller}: {found:?}"
        );
    }
    let three = targets(&result, "use.ts::three");
    assert!(
        three.contains(&"v3/types.ts::ZodString.regex".to_string()),
        "{three:?}"
    );
    let absent = targets(&result, "use.ts::absent");
    assert!(
        absent.iter().all(|target| !target.starts_with("v3/")),
        "v4's ZodString has no only3: {absent:?}"
    );
}
