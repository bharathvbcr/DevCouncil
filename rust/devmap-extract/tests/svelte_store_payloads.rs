use devmap_extract::extract_file;
use devmap_extract::model::{SvelteStorePayload, SvelteStorePayloadKind};

fn payloads(path: &str, source: &str) -> Vec<SvelteStorePayload> {
    extract_file(path, source).svelte_store_payloads
}

#[test]
fn extracts_explicit_readable_and_writable_annotations() {
    let ts = r#"
import { readable, writable, type Readable, type Writable } from "svelte/store";
export interface HostProfile { os: string; }
export interface DraftState { text: string; }
export const hostPlatform: Readable<HostProfile> = readable({ os: "mac" });
export const draft: Writable<DraftState | null> = writable(null);
"#;
    let facts = payloads("src/lib/stores/platformStore.ts", ts);
    assert!(
        facts.contains(&SvelteStorePayload {
            name: "hostPlatform".into(),
            scope: None,
            kind: SvelteStorePayloadKind::Binding,
            payload_type: "HostProfile".into(),
        }),
        "expected hostPlatform -> HostProfile, got {facts:?}"
    );
    assert!(
        facts.contains(&SvelteStorePayload {
            name: "draft".into(),
            scope: None,
            kind: SvelteStorePayloadKind::Binding,
            payload_type: "DraftState".into(),
        }),
        "expected draft -> DraftState (nullable stripped), got {facts:?}"
    );
}

#[test]
fn extracts_interface_extending_readable_or_writable() {
    let ts = r#"
import type { Readable } from "svelte/store";
export interface FeatureState { disabled: readonly string[]; }
export interface FeatureStore extends Readable<FeatureState> {
    load(): Promise<void>;
}
"#;
    let facts = payloads("src/lib/features/featureStore.ts", ts);
    assert!(
        facts.contains(&SvelteStorePayload {
            name: "FeatureStore".into(),
            scope: None,
            kind: SvelteStorePayloadKind::StoreType,
            payload_type: "FeatureState".into(),
        }),
        "expected FeatureStore -> FeatureState, got {facts:?}"
    );
}

#[test]
fn extracts_writable_readable_and_typed_derived_initializers_and_nullable_unions() {
    let ts = r#"
import { writable, readable, derived } from "svelte/store";
export interface SetupWizardState { open: boolean; }
export interface ToolsStatus { ready: boolean; }
export interface MenuState { visible: boolean; }
export interface DerivedSummary { count: number; }
const wizard = writable<SetupWizardState>({ open: false });
const status = writable<ToolsStatus | null>(null);
export const nativeMenuState = readable<MenuState>({ visible: true });
export const summary = derived<typeof wizard, DerivedSummary>(wizard, ($w) => ({ count: $w.open ? 1 : 0 }));
export const summaryFromReturn = derived(wizard, ($w): DerivedSummary | undefined => ({ count: 0 }));
export function computeSummary(w: SetupWizardState): DerivedSummary { return { count: w.open ? 1 : 0 }; }
export const summaryFromNamedFn = derived(wizard, computeSummary);
"#;
    let facts = payloads("src/lib/tools/onboardingStore.ts", ts);
    for (name, ty) in [
        ("wizard", "SetupWizardState"),
        ("status", "ToolsStatus"),
        ("nativeMenuState", "MenuState"),
        ("summary", "DerivedSummary"),
        ("summaryFromReturn", "DerivedSummary"),
        ("summaryFromNamedFn", "DerivedSummary"),
    ] {
        assert!(
            facts.contains(&SvelteStorePayload {
                name: name.into(),
                scope: None,
                kind: SvelteStorePayloadKind::Binding,
                payload_type: ty.into(),
            }),
            "expected {name} -> {ty}, got {facts:?}"
        );
    }
}

#[test]
fn extracts_custom_store_factory_returning_subscribe() {
    let ts = r#"
import { writable } from "svelte/store";
export interface RepoState { currentPath: string | null; }
export function createRepoStore() {
    const { subscribe, set } = writable<RepoState>({ currentPath: null });
    const store = {
        subscribe,
        reset() { set({ currentPath: null }); },
    };
    return store;
}
export const repoStore = createRepoStore();

export interface GraphState { commits: string[]; }
export function createGraphStore() {
    const { subscribe, set } = writable<GraphState>({ commits: [] });
    const api = { subscribe, clear() { set({ commits: [] }); } };
    return { ...api, extra() {} };
}
"#;
    let facts = payloads("src/lib/stores/repoStore.ts", ts);
    assert!(
        facts.contains(&SvelteStorePayload {
            name: "createRepoStore".into(),
            scope: None,
            kind: SvelteStorePayloadKind::Factory,
            payload_type: "RepoState".into(),
        }),
        "expected createRepoStore -> RepoState, got {facts:?}"
    );
    assert!(
        facts.contains(&SvelteStorePayload {
            name: "createGraphStore".into(),
            scope: None,
            kind: SvelteStorePayloadKind::Factory,
            payload_type: "GraphState".into(),
        }),
        "expected createGraphStore -> GraphState (via spread ...api), got {facts:?}"
    );
}

#[test]
fn abstains_on_primitive_builtin_containers_and_conflicting_factory_payloads() {
    let ts = r#"
import { writable, type Readable } from "svelte/store";
export interface Item { id: string; }
export interface Alpha { a: number; }
export interface Beta { b: number; }

export const count = writable<number>(0);
export const items = writable<Array<Item>>([]);
export const byId = writable<Map<string, Item>>(new Map());
export const list: Readable<readonly Item[]> = writable([]);

export function createAmbiguousStore(flag: boolean) {
    const a = writable<Alpha>({ a: 1 });
    const b = writable<Beta>({ b: 2 });
    return {
        subscribe(fn: any) {
            return flag ? a.subscribe(fn) : b.subscribe(fn);
        },
    };
}
"#;
    let facts = payloads("src/lib/stores/abstentions.ts", ts);
    let module_level: Vec<_> = facts.iter().filter(|f| f.scope.is_none()).collect();
    assert!(
        module_level.is_empty(),
        "primitives, builtin containers, and conflicting factories must abstain at module/factory level, got {module_level:?}"
    );
}

#[test]
fn extracts_store_payloads_inside_svelte_script_block() {
    let svelte = r#"<script lang="ts">
import { writable } from "svelte/store";
interface LocalState { open: boolean; }
const localStore = writable<LocalState>({ open: false });
</script>
<div>{$localStore.open}</div>
"#;
    let facts = payloads("src/Component.svelte", svelte);
    assert!(
        facts.contains(&SvelteStorePayload {
            name: "localStore".into(),
            scope: None,
            kind: SvelteStorePayloadKind::Binding,
            payload_type: "LocalState".into(),
        }),
        "expected localStore -> LocalState in .svelte, got {facts:?}"
    );
}

#[test]
fn extracts_typed_initial_value_and_return_type_of_factory_store_alias() {
    let ts = r#"
import { writable } from "svelte/store";
interface TourState { open: boolean; step: number; }
export function createProductTour() {
  let state: TourState = { open: false, step: 0 };
  const { subscribe, set } = writable(state);
  return { subscribe, reset() { set(state); } };
}
export type ProductTourStore = ReturnType<typeof createProductTour>;
"#;
    let facts = payloads("src/productTour.ts", ts);
    assert!(
        facts.contains(&SvelteStorePayload {
            name: "createProductTour".into(),
            scope: None,
            kind: SvelteStorePayloadKind::Factory,
            payload_type: "TourState".into(),
        }),
        "expected createProductTour -> TourState, got {facts:?}"
    );
    assert!(
        facts.contains(&SvelteStorePayload {
            name: "ProductTourStore".into(),
            scope: None,
            kind: SvelteStorePayloadKind::StoreType,
            payload_type: "TourState".into(),
        }),
        "expected ProductTourStore -> TourState, got {facts:?}"
    );
}
