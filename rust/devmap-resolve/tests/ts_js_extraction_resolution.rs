use devmap_extract::extract_file;
use devmap_resolve::Resolver;

fn calls_from(files: &[(&str, &str)], caller: &str) -> Vec<String> {
    let extractions: Vec<_> = files
        .iter()
        .map(|(path, src)| extract_file(path, src))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let result = resolver.resolve_all(&extractions).unwrap();
    result
        .edges
        .into_iter()
        .filter(|e| e.source_symbol == caller)
        .map(|e| e.target_symbol)
        .collect()
}

#[test]
fn cross_file_ts_interface_fields_and_constructor_parameter_properties_resolve() {
    let types = "\
export class Engine {
  zzstart() {}
}
export class Decoy {
  zzstart() {}
}
export interface AppContext {
  engine: Engine;
}
export class Runner {
  constructor(private readonly engine: Engine) {}
  boot() {
    this.engine.zzstart();
  }
}
";
    let caller = "\
import { AppContext, Runner } from './types';
export function runFromContext(ctx: AppContext) {
  ctx.engine.zzstart();
}
export function runFromRunner(r: Runner) {
  r.engine.zzstart();
}
";
    let from_ctx = calls_from(
        &[("src/types.ts", types), ("src/use.ts", caller)],
        "src/use.ts::runFromContext",
    );
    assert!(
        from_ctx.iter().any(|t| t == "src/types.ts::Engine.zzstart"),
        "expected cross-file interface property_signature call, got {from_ctx:?}"
    );
    let from_runner = calls_from(
        &[("src/types.ts", types), ("src/use.ts", caller)],
        "src/use.ts::runFromRunner",
    );
    assert!(
        from_runner
            .iter()
            .any(|t| t == "src/types.ts::Engine.zzstart"),
        "expected cross-file constructor parameter property call, got {from_runner:?}"
    );
    let from_boot = calls_from(
        &[("src/types.ts", types), ("src/use.ts", caller)],
        "src/types.ts::Runner.boot",
    );
    assert!(
        from_boot
            .iter()
            .any(|t| t == "src/types.ts::Engine.zzstart"),
        "expected same-class constructor parameter property call, got {from_boot:?}"
    );
}

#[test]
fn ts_typed_variable_declarators_and_nullable_or_readonly_wrappers_resolve_and_refuse_unsafe_types()
{
    let svc = "\
export class Svc {
  zzexec() {}
}
export class Other {
  zzexec() {}
}
export function getRaw(): any {
  return null;
}
export function makeNullable(): Svc | null {
  return new Svc();
}
export function makeUndef(): Svc | undefined {
  return new Svc();
}
export function makeReadonly(): Readonly<Svc> {
  return new Svc();
}
export async function loadAsync(): Promise<Svc> {
  return new Svc();
}
export function makeUnion(): Svc | Other {
  return new Svc();
}
export function makeArray(): Array<Svc> {
  return [];
}
export function makeMap(): Map<string, Svc> {
  return new Map();
}
";
    let caller = "\
import {
  Svc, Other, getRaw, makeNullable, makeUndef, makeReadonly,
  loadAsync, makeUnion, makeArray, makeMap,
} from './svc';

export function viaTypedLocal() {
  const s: Svc = getRaw();
  s.zzexec();
}
export function viaNullableLocal() {
  const s: Svc | null = getRaw();
  s.zzexec();
}
export function viaReadonlyLocal() {
  const s: Readonly<Svc> = getRaw();
  s.zzexec();
}
export function viaNullableReturn() {
  const s = makeNullable();
  s.zzexec();
}
export function viaUndefReturn() {
  const s = makeUndef();
  s.zzexec();
}
export function viaReadonlyReturn() {
  const s = makeReadonly();
  s.zzexec();
}
export async function viaAwaitedPromise() {
  const s = await loadAsync();
  s.zzexec();
}
export function viaUnawaitedPromise() {
  const p = loadAsync();
  p.zzexec();
}
export function viaMultiUnion() {
  const s = makeUnion();
  s.zzexec();
}
export function viaArrayReturn() {
  const xs = makeArray();
  xs.zzexec();
}
export function viaMapReturn() {
  const m = makeMap();
  m.zzexec();
}
export function viaMultiUnionLocal() {
  const s: Svc | Other = getRaw();
  s.zzexec();
}
";
    let files = [("src/svc.ts", svc), ("src/caller.ts", caller)];
    for fn_name in [
        "viaTypedLocal",
        "viaNullableLocal",
        "viaReadonlyLocal",
        "viaNullableReturn",
        "viaUndefReturn",
        "viaReadonlyReturn",
        "viaAwaitedPromise",
    ] {
        let targets = calls_from(&files, &format!("src/caller.ts::{fn_name}"));
        assert!(
            targets.iter().any(|t| t == "src/svc.ts::Svc.zzexec"),
            "{fn_name} should resolve to Svc.zzexec, got {targets:?}"
        );
    }
    for fn_name in [
        "viaUnawaitedPromise",
        "viaMultiUnion",
        "viaArrayReturn",
        "viaMapReturn",
        "viaMultiUnionLocal",
    ] {
        let targets = calls_from(&files, &format!("src/caller.ts::{fn_name}"));
        assert!(
            !targets.iter().any(|t| t == "src/svc.ts::Svc.zzexec"),
            "{fn_name} must abstain and not resolve to Svc.zzexec, got {targets:?}"
        );
    }
}

#[test]
fn jsts_inherited_method_resolves_for_calls_and_value_uses() {
    let base = "\
export class BaseWorker {
  zzprocess() {}
}
export class Unrelated {
  zzprocess() {}
}
export class DerivedWorker extends BaseWorker {}
";
    let caller = "\
import { DerivedWorker } from './base';
export function callInherited(w: DerivedWorker) {
  w.zzprocess();
}
export function valueInherited(w: DerivedWorker) {
  const fnRef = w.zzprocess;
  return fnRef;
}
";
    let files = [("src/base.ts", base), ("src/use.ts", caller)];
    let call_targets = calls_from(&files, "src/use.ts::callInherited");
    assert!(
        call_targets
            .iter()
            .any(|t| t == "src/base.ts::BaseWorker.zzprocess"),
        "expected inherited call edge, got {call_targets:?}"
    );
    let value_targets = calls_from(&files, "src/use.ts::valueInherited");
    assert!(
        value_targets
            .iter()
            .any(|t| t == "src/base.ts::BaseWorker.zzprocess"),
        "expected inherited value reference edge, got {value_targets:?}"
    );
}

#[test]
fn plain_js_this_field_initializer_resolves_and_poisons_on_conflict_or_shadowing() {
    let js = "\
export class Foo {
  zzwork() {}
}
export class Bar {
  zzwork() {}
}
export class CleanHolder {
  constructor() {
    this.worker = new Foo();
  }
  run() {
    this.worker.zzwork();
  }
}
export class ConflictingHolder {
  constructor() {
    this.worker = new Foo();
  }
  reset() {
    this.worker = new Bar();
  }
  run() {
    this.worker.zzwork();
  }
}
export class ShadowedHolder {
  constructor(Foo) {
    this.worker = new Foo();
  }
  run() {
    this.worker.zzwork();
  }
}
";
    let files = [("src/app.js", js)];
    let clean = calls_from(&files, "src/app.js::CleanHolder.run");
    assert!(
        clean.iter().any(|t| t == "src/app.js::Foo.zzwork"),
        "expected CleanHolder.run -> Foo.zzwork, got {clean:?}"
    );
    let conflict = calls_from(&files, "src/app.js::ConflictingHolder.run");
    assert!(
        !conflict.iter().any(|t| t.ends_with(".zzwork")),
        "conflicting initializers must poison field and abstain, got {conflict:?}"
    );
    let shadowed = calls_from(&files, "src/app.js::ShadowedHolder.run");
    assert!(
        !shadowed.iter().any(|t| t.ends_with(".zzwork")),
        "shadowed constructor parameter must poison field and abstain, got {shadowed:?}"
    );
}

#[test]
fn sfc_svelte_vue_and_astro_ts_scripts_resolve_interface_fields_and_cross_file_receivers() {
    let svc = "\
export class Engine {
  zzping() {}
}
export class Decoy {
  zzping() {}
}
export interface Env {
  engine: Engine;
}
";
    let svelte = "\
<script lang=\"ts\">
import { Engine, Env } from './svc';
export function trigger(env: Env) {
  env.engine.zzping();
}
export function triggerLocal(raw: any) {
  const e: Engine = raw;
  e.zzping();
}
</script>
<button />
";
    let vue = "\
<script lang=\"ts\">
import { Engine, Env } from './svc';
export function trigger(env: Env) {
  env.engine.zzping();
}
export function triggerLocal(raw: any) {
  const e: Engine = raw;
  e.zzping();
}
</script>
<template><div /></template>
";
    let astro = "\
---
import { Engine, Env } from './svc';
export function trigger(env: Env) {
  env.engine.zzping();
}
export function triggerLocal(raw: any) {
  const e: Engine = raw;
  e.zzping();
}
---
<div />
";
    for (path, src) in [
        ("src/Comp.svelte", svelte),
        ("src/Comp.vue", vue),
        ("src/Comp.astro", astro),
    ] {
        let targets = calls_from(
            &[("src/svc.ts", svc), (path, src)],
            &format!("{path}::trigger"),
        );
        assert!(
            targets.iter().any(|t| t == "src/svc.ts::Engine.zzping"),
            "{path} should resolve cross-file interface field call to Engine.zzping, got {targets:?}"
        );
        let local_targets = calls_from(
            &[("src/svc.ts", svc), (path, src)],
            &format!("{path}::triggerLocal"),
        );
        assert!(
            local_targets
                .iter()
                .any(|t| t == "src/svc.ts::Engine.zzping"),
            "{path} should resolve typed local call to Engine.zzping, got {local_targets:?}"
        );
    }
}
