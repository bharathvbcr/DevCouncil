//! JsTs resolver-only pass for cross-file fields, inherited methods, and
//! transparent nullable/Readonly type wrappers.

use devmap_extract::extract_file;
use devmap_extract::model::{EdgeKind, Extraction};
use devmap_resolve::Resolver;

fn resolve_edges(files: &[(&str, &str)]) -> Vec<(String, String, EdgeKind)> {
    let extractions: Vec<Extraction> = files
        .iter()
        .map(|(path, source)| extract_file(path, source))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    resolver
        .resolve_all(&extractions)
        .expect("resolution")
        .edges
        .into_iter()
        .map(|edge| (edge.source_symbol, edge.target_symbol, edge.edge_kind))
        .collect()
}

fn has_call(edges: &[(String, String, EdgeKind)], from: &str, to: &str) -> bool {
    edges
        .iter()
        .any(|(s, t, k)| *k == EdgeKind::Calls && s == from && t == to)
}

fn has_ref(edges: &[(String, String, EdgeKind)], from: &str, to: &str) -> bool {
    edges
        .iter()
        .any(|(s, t, k)| *k == EdgeKind::References && s == from && t == to)
}

#[test]
fn cross_file_jsts_field_chain_on_imported_class_resolves() {
    let edges = resolve_edges(&[
        (
            "src/svc.ts",
            "export class Svc {\n  ping(): void {}\n}\n",
        ),
        (
            "src/holder.ts",
            "import { Svc } from './svc';\nexport class Holder {\n  svc: Svc;\n}\n",
        ),
        (
            "src/app.ts",
            "import { Holder } from './holder';\nexport function run(h: Holder): void {\n  h.svc.ping();\n}\n",
        ),
    ]);
    assert!(
        has_call(&edges, "src/app.ts::run", "src/svc.ts::Svc.ping"),
        "expected cross-file field chain h.svc.ping() to resolve: {edges:?}"
    );
}

#[test]
fn cross_file_jsts_multi_hop_field_chain_resolves() {
    let edges = resolve_edges(&[
        (
            "src/engine.ts",
            "export class Engine {\n  tick(): void {}\n}\n",
        ),
        (
            "src/inner.ts",
            "import { Engine } from './engine';\nexport class Inner {\n  engine: Engine;\n}\n",
        ),
        (
            "src/outer.ts",
            "import { Inner } from './inner';\nexport class Outer {\n  inner: Inner;\n}\n",
        ),
        (
            "src/app.ts",
            "import { Outer } from './outer';\nexport function run(o: Outer): void {\n  o.inner.engine.tick();\n}\n",
        ),
    ]);
    assert!(
        has_call(&edges, "src/app.ts::run", "src/engine.ts::Engine.tick"),
        "expected multi-hop cross-file field chain o.inner.engine.tick() to resolve: {edges:?}"
    );
}

#[test]
fn cross_file_jsts_aliased_import_field_chain_resolves() {
    let edges = resolve_edges(&[
        (
            "src/svc.ts",
            "export class Svc {\n  ping(): void {}\n}\n",
        ),
        (
            "src/holder.ts",
            "import { Svc } from './svc';\nexport class Holder {\n  svc: Svc;\n}\n",
        ),
        (
            "src/app.ts",
            "import { Holder as LocalHolder } from './holder';\nexport function run(h: LocalHolder): void {\n  h.svc.ping();\n}\n",
        ),
    ]);
    assert!(
        has_call(&edges, "src/app.ts::run", "src/svc.ts::Svc.ping"),
        "expected aliased import field chain to resolve: {edges:?}"
    );
}

#[test]
fn cross_file_jsts_field_abstains_when_owner_is_external_import() {
    let edges = resolve_edges(&[
        (
            "src/svc.ts",
            "export class Svc {\n  ping(): void {}\n}\n",
        ),
        (
            "src/holder.ts",
            "import { Svc } from './svc';\nexport class Holder {\n  svc: Svc;\n}\n",
        ),
        (
            "src/app.ts",
            "import { Holder } from 'external-pkg';\nexport function run(h: Holder): void {\n  h.svc.ping();\n}\n",
        ),
    ]);
    assert!(
        !has_call(&edges, "src/app.ts::run", "src/svc.ts::Svc.ping"),
        "must abstain when Holder is imported from an external package: {edges:?}"
    );
}

#[test]
fn jsts_inherited_method_call_and_value_reference_resolve_across_files() {
    let edges = resolve_edges(&[
        (
            "src/base.ts",
            "export class Base {\n  greet(): string { return 'hi'; }\n  farewell(): string { return 'bye'; }\n}\n",
        ),
        (
            "src/sub.ts",
            "import { Base } from './base';\nexport class Sub extends Base {\n  selfCall(): string {\n    return this.greet();\n  }\n}\n",
        ),
        (
            "src/app.ts",
            "import { Sub } from './sub';\nexport function useSub(s: Sub): () => string {\n  s.greet();\n  return s.farewell;\n}\n",
        ),
    ]);
    assert!(
        has_call(
            &edges,
            "src/sub.ts::Sub.selfCall",
            "src/base.ts::Base.greet"
        ),
        "expected this.greet() in Sub to resolve to Base.greet: {edges:?}"
    );
    assert!(
        has_call(&edges, "src/app.ts::useSub", "src/base.ts::Base.greet"),
        "expected s.greet() to resolve to Base.greet: {edges:?}"
    );
    assert!(
        has_ref(&edges, "src/app.ts::useSub", "src/base.ts::Base.farewell"),
        "expected value-use s.farewell to resolve to Base.farewell: {edges:?}"
    );
}

#[test]
fn jsts_inherited_method_abstains_on_ambiguous_supertypes() {
    let edges = resolve_edges(&[
        (
            "src/a.ts",
            "export interface Alpha {\n  run(): void;\n}\n",
        ),
        (
            "src/b.ts",
            "export interface Beta {\n  run(): void;\n}\n",
        ),
        (
            "src/c.ts",
            "import { Alpha } from './a';\nimport { Beta } from './b';\nexport interface Combined extends Alpha, Beta {}\nexport function go(c: Combined): void {\n  c.run();\n}\n",
        ),
    ]);
    assert!(
        !has_call(&edges, "src/c.ts::go", "src/a.ts::Alpha.run")
            && !has_call(&edges, "src/c.ts::go", "src/b.ts::Beta.run"),
        "must abstain when two supertypes define run(): {edges:?}"
    );
}

#[test]
fn jsts_nullable_and_readonly_return_types_resolve_while_multi_unions_and_containers_refuse() {
    let edges = resolve_edges(&[
        (
            "src/svc.ts",
            "export class Svc {\n  ping(): void {}\n}\n\
             export class Other {\n  ping(): void {}\n}\n\
             export function getNullable(): Svc | null { return null; }\n\
             export function getUndef(): undefined | Svc { return undefined; }\n\
             export function getBothNullish(): Svc | null | undefined { return null; }\n\
             export function getReadonly(): Readonly<Svc> { return new Svc(); }\n\
             export function getNestedWrap(): Readonly<Svc | null> | undefined { return null; }\n\
             export function getMultiUnion(): Svc | Other { return new Svc(); }\n\
             export function getArray(): Array<Svc> { return []; }\n\
             export function getPromise(): Promise<Svc> { return Promise.resolve(new Svc()); }\n\
             export function getReadonlyArray(): Readonly<Array<Svc>> { return []; }\n",
        ),
        (
            "src/app.ts",
            "import {\n\
             \x20 getNullable,\n\
             \x20 getUndef,\n\
             \x20 getBothNullish,\n\
             \x20 getReadonly,\n\
             \x20 getNestedWrap,\n\
             \x20 getMultiUnion,\n\
             \x20 getArray,\n\
             \x20 getPromise,\n\
             \x20 getReadonlyArray,\n\
             } from './svc';\n\
             export function nullable(): void {\n  const s = getNullable();\n  s?.ping();\n}\n\
             export function undef(): void {\n  const s = getUndef();\n  s?.ping();\n}\n\
             export function bothNullish(): void {\n  const s = getBothNullish();\n  s?.ping();\n}\n\
             export function readonlyWrap(): void {\n  const s = getReadonly();\n  s.ping();\n}\n\
             export function nestedWrap(): void {\n  const s = getNestedWrap();\n  s?.ping();\n}\n\
             export function multiUnion(): void {\n  const s = getMultiUnion();\n  s.ping();\n}\n\
             export function arrayContainer(): void {\n  const s = getArray();\n  s.ping();\n}\n\
             export function promiseContainer(): void {\n  const s = getPromise();\n  s.ping();\n}\n\
             export function readonlyArray(): void {\n  const s = getReadonlyArray();\n  s.ping();\n}\n",
        ),
    ]);
    assert!(
        has_call(&edges, "src/app.ts::nullable", "src/svc.ts::Svc.ping"),
        "Svc | null return type should normalize to Svc: {edges:?}"
    );
    assert!(
        has_call(&edges, "src/app.ts::undef", "src/svc.ts::Svc.ping"),
        "undefined | Svc return type should normalize to Svc: {edges:?}"
    );
    assert!(
        has_call(&edges, "src/app.ts::bothNullish", "src/svc.ts::Svc.ping"),
        "Svc | null | undefined return type should normalize to Svc: {edges:?}"
    );
    assert!(
        has_call(&edges, "src/app.ts::readonlyWrap", "src/svc.ts::Svc.ping"),
        "Readonly<Svc> return type should normalize to Svc: {edges:?}"
    );
    assert!(
        has_call(&edges, "src/app.ts::nestedWrap", "src/svc.ts::Svc.ping"),
        "Readonly<Svc | null> | undefined return type should normalize to Svc: {edges:?}"
    );
    assert!(
        !has_call(&edges, "src/app.ts::multiUnion", "src/svc.ts::Svc.ping")
            && !has_call(&edges, "src/app.ts::multiUnion", "src/svc.ts::Other.ping"),
        "Svc | Other return type must return None: {edges:?}"
    );
    assert!(
        !has_call(&edges, "src/app.ts::arrayContainer", "src/svc.ts::Svc.ping"),
        "Array<Svc> return type must return None: {edges:?}"
    );
    assert!(
        !has_call(
            &edges,
            "src/app.ts::promiseContainer",
            "src/svc.ts::Svc.ping"
        ),
        "Promise<Svc> return type must return None: {edges:?}"
    );
    assert!(
        !has_call(&edges, "src/app.ts::readonlyArray", "src/svc.ts::Svc.ping"),
        "Readonly<Array<Svc>> return type must return None: {edges:?}"
    );
}
