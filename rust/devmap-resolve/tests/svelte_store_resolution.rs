use devmap_extract::extract_file;
use devmap_extract::model::Extraction;
use devmap_resolve::{Resolver, UnresolvedClass};

fn resolve_files(files: &[(&str, &str)]) -> devmap_resolve::ResolutionResult {
    let extractions: Vec<Extraction> = files
        .iter()
        .map(|(path, body)| extract_file(path, body))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    resolver.resolve_all(&extractions).expect("resolution")
}

fn svelte_edge_targets(
    result: &devmap_resolve::ResolutionResult,
    source_file: &str,
) -> Vec<String> {
    result
        .edges
        .iter()
        .filter(|e| e.source_file == source_file)
        .map(|e| e.target_symbol.clone())
        .collect()
}

#[test]
fn resolves_direct_and_chained_svelte_store_reads_from_custom_factory() {
    let store_ts = r#"
import { writable } from "svelte/store";

export interface DecoyTab {
    path: string;
}

export interface DecoyState {
    currentPath: string | null;
    activeTab: DecoyTab | null;
}

export interface RepoTab {
    path: string;
}

export interface RepoState {
    currentPath: string | null;
    activeTab: RepoTab | null;
}

export function createRepoStore() {
    const { subscribe, set } = writable<RepoState>({ currentPath: null, activeTab: null });
    const store = {
        subscribe,
        reset() { set({ currentPath: null, activeTab: null }); },
    };
    return store;
}

export const repoStore = createRepoStore();
"#;
    let component = r#"<script lang="ts">
import { repoStore } from "./lib/stores/repoStore";

function readPaths() {
    const p1 = $repoStore.currentPath;
    const p2 = $repoStore.activeTab.path;
    return [p1, p2];
}
</script>
<div>{$repoStore.currentPath}</div>
"#;
    let result = resolve_files(&[
        ("src/lib/stores/repoStore.ts", store_ts),
        ("src/App.svelte", component),
    ]);
    let targets = svelte_edge_targets(&result, "src/App.svelte");
    assert!(
        targets.iter().any(|t| t == "src/lib/stores/repoStore.ts::RepoState.currentPath"),
        "expected $repoStore.currentPath -> RepoState.currentPath, got edges={targets:?}, unresolved={:?}",
        result.unresolved
    );
    assert!(
        targets.iter().any(|t| t == "src/lib/stores/repoStore.ts::RepoState.activeTab"),
        "expected $repoStore.activeTab -> RepoState.activeTab, got edges={targets:?}, unresolved={:?}",
        result.unresolved
    );
    assert!(
        targets.iter().any(|t| t == "src/lib/stores/repoStore.ts::RepoTab.path"),
        "expected $repoStore.activeTab.path -> RepoTab.path, got edges={targets:?}, unresolved={:?}",
        result.unresolved
    );
}

#[test]
fn resolves_interface_extending_readable_store() {
    let store_ts = r#"
import { writable, type Readable } from "svelte/store";

export interface DecoyFeatures {
    disabled: readonly string[];
}

export interface FeatureState {
    disabled: readonly string[];
}

export interface FeatureStore extends Readable<FeatureState> {
    load(): Promise<void>;
}

export function createFeatureStore(): FeatureStore {
    const state = writable<FeatureState>({ disabled: [] });
    return {
        subscribe: state.subscribe,
        async load() {},
    };
}

export const featureStore: FeatureStore = createFeatureStore();
"#;
    let component = r#"<script lang="ts">
import { featureStore } from "./lib/features/featureStore";

function isOff() {
    return $featureStore.disabled;
}
</script>
"#;
    let result = resolve_files(&[
        ("src/lib/features/featureStore.ts", store_ts),
        ("src/App.svelte", component),
    ]);
    let targets = svelte_edge_targets(&result, "src/App.svelte");
    assert!(
        targets.iter().any(|t| t == "src/lib/features/featureStore.ts::FeatureState.disabled"),
        "expected $featureStore.disabled -> FeatureState.disabled, got edges={targets:?}, unresolved={:?}",
        result.unresolved
    );
}

#[test]
fn resolves_explicit_readable_annotation_and_nullable_writable_store() {
    let platform_ts = r#"
import { readable, writable, type Readable } from "svelte/store";

export interface DecoyHost {
    os: string;
    ready: boolean;
}

export interface HostProfile {
    os: string;
}

export interface ToolsStatus {
    ready: boolean;
}

export const hostPlatform: Readable<HostProfile> = readable({ os: "macos" });
export const toolsStatus = writable<ToolsStatus | null>(null);
"#;
    let component = r#"<script lang="ts">
import { hostPlatform, toolsStatus } from "./lib/stores/platformStore";

function check() {
    const platformOs = $hostPlatform.os;
    const isReady = $toolsStatus?.ready;
    return [platformOs, isReady];
}
</script>
"#;
    let result = resolve_files(&[
        ("src/lib/stores/platformStore.ts", platform_ts),
        ("src/AgentInbox.svelte", component),
    ]);
    let targets = svelte_edge_targets(&result, "src/AgentInbox.svelte");
    assert!(
        targets
            .iter()
            .any(|t| t == "src/lib/stores/platformStore.ts::HostProfile.os"),
        "expected $hostPlatform.os -> HostProfile.os, got edges={targets:?}, unresolved={:?}",
        result.unresolved
    );
    assert!(
        targets
            .iter()
            .any(|t| t == "src/lib/stores/platformStore.ts::ToolsStatus.ready"),
        "expected $toolsStatus?.ready -> ToolsStatus.ready, got edges={targets:?}, unresolved={:?}",
        result.unresolved
    );
}

#[test]
fn literal_local_dollar_variable_wins_over_store_auto_subscription_in_svelte() {
    let store_ts = r#"
import { writable } from "svelte/store";

export interface StoreState {
    value: string;
}

export interface LocalBox {
    value: number;
}

export const box = writable<StoreState>({ value: "from-store" });
"#;
    let component = r#"<script lang="ts">
import { box, type LocalBox } from "./store";

function readLocal($box: LocalBox) {
    return $box.value;
}
</script>
"#;
    let result = resolve_files(&[("src/store.ts", store_ts), ("src/App.svelte", component)]);
    let targets: Vec<&str> = result
        .edges
        .iter()
        .filter(|e| e.source_symbol == "src/App.svelte::readLocal")
        .map(|e| e.target_symbol.as_str())
        .collect();
    assert!(
        targets.contains(&"src/store.ts::LocalBox.value"),
        "expected literal local $box to win over store auto-subscription, got {targets:?}"
    );
    assert!(
        !targets.contains(&"src/store.ts::StoreState.value"),
        "must not resolve to StoreState.value when literal local $box shadows it: {targets:?}"
    );
}

#[test]
fn non_svelte_ts_does_not_strip_dollar_prefix() {
    let store_ts = r#"
import { writable } from "svelte/store";

export interface RepoState {
    currentPath: string;
}

export const repoStore = writable<RepoState>({ currentPath: "/" });
"#;
    let caller_ts = r#"
import { repoStore } from "./repoStore";

export function readInTs() {
    return ($repoStore as any).currentPath;
}
"#;
    let result = resolve_files(&[("src/repoStore.ts", store_ts), ("src/caller.ts", caller_ts)]);
    let targets: Vec<&str> = result
        .edges
        .iter()
        .filter(|e| e.source_symbol == "src/caller.ts::readInTs")
        .map(|e| e.target_symbol.as_str())
        .collect();
    assert!(
        !targets.contains(&"src/repoStore.ts::RepoState.currentPath"),
        "non-Svelte .ts must never strip $ prefix on receivers: {targets:?}"
    );
}

#[test]
fn classifies_svelte_5_rune_member_calls_as_host_global() {
    let component = r#"<script lang="ts">
interface Item { id: string; }
let items = $state.raw<Item[]>([]);
const uid = $props.id();
const count = $derived.by(() => items.length);
$effect.pre(() => {
    const snap = $state.snapshot(items);
    console.log(uid, count, snap);
});
</script>
"#;
    let result = resolve_files(&[("src/Runes.svelte", component)]);
    for (receiver, callee) in [
        ("$derived", "by"),
        ("$state", "raw"),
        ("$props", "id"),
        ("$state", "snapshot"),
        ("$effect", "pre"),
    ] {
        let matching: Vec<_> = result
            .unresolved
            .iter()
            .filter(|u| u.callee_name == callee && u.receiver.as_deref() == Some(receiver))
            .collect();
        assert!(
            !matching.is_empty(),
            "expected unresolved entry for {receiver}.{callee}, all unresolved={:?}",
            result.unresolved
        );
        for row in matching {
            assert_eq!(
                row.class,
                UnresolvedClass::HostGlobal {
                    environment: "svelte".to_string()
                },
                "expected {receiver}.{callee} to be HostGlobal(svelte), got {:?}",
                row.class
            );
        }
    }
}

#[test]
fn resolves_aliased_interface_store_property() {
    let diagnostics_ts = r#"
import type { Readable } from "svelte/store";
export interface DiagnosticsHealth {
    persistence: string;
}
export interface DecoyHealth {
    persistence: string;
}
export interface DiagnosticsStore {
    readonly health: Readable<DiagnosticsHealth>;
}
export const diagnostics: DiagnosticsStore = {} as DiagnosticsStore;
"#;
    let modal = r#"<script lang="ts">
import { diagnostics } from "./diagnostics";
const diagnosticHealth = diagnostics.health;
const mode = $diagnosticHealth.persistence;
console.log(mode);
</script>
"#;
    let result = resolve_files(&[
        ("src/diagnostics.ts", diagnostics_ts),
        ("src/Modal.svelte", modal),
    ]);
    let targets = svelte_edge_targets(&result, "src/Modal.svelte");
    assert!(
        targets
            .iter()
            .any(|t| t == "src/diagnostics.ts::DiagnosticsHealth.persistence"),
        "expected $diagnosticHealth.persistence -> DiagnosticsHealth.persistence; targets={targets:?}"
    );
}
