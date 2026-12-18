//! Extraction tests for Svelte 5 runes (`$state<T>`, `$state.raw<T>`,
//! `$derived<T>`, transparent rune initializer unwrapping, typed `$props()`
//! destructuring) and `{#each}` template collection-element bindings.

use devmap_extract::extract_file;
use devmap_extract::model::{
    ReferenceKind, SvelteStorePayloadKind, JS_BUILTIN_SLOT, JS_ELEMENT_SLOT,
};

fn type_assignments(source: &str, path: &str) -> Vec<(String, String)> {
    let ext = extract_file(path, source);
    ext.references
        .into_iter()
        .filter(|r| r.kind == ReferenceKind::Type)
        .filter_map(|r| Some((r.assigned_to?, r.name)))
        .collect()
}

#[test]
fn svelte5_rune_generic_type_arguments_emit_type_and_slot_bindings() {
    let source = r#"<script lang="ts">
interface TabState {
  tabs: SplitGroup[];
  activeId: string;
}
interface SplitGroup {
  id: string;
}
interface SplitNode {
  kind: string;
}
interface RawEntry {
  value: number;
}
declare function untrack<T>(fn: () => T): T;
declare function initialTabs(): TabState;

let tabState = $state<TabState>(untrack(initialTabs));
let rawEntry = $state.raw<RawEntry>({ value: 1 });
let splitGroups = $state<SplitGroup[]>([]);
let splitRoot = $derived<SplitNode | null>(null);
let deferredTabs = $state<ReadonlySet<string>>(new Set());
let draft = $state<string>("");
let explicit: RawEntry = $state<TabState>(untrack(initialTabs));

const active = tabState.activeId;
const count = splitGroups.length;
const rootKind = splitRoot?.kind;
const entryVal = rawEntry.value;
</script>
"#;
    let assigned = type_assignments(source, "src/TerminalPanel.svelte");

    assert!(
        assigned
            .iter()
            .any(|(slot, ty)| slot == "tabState" && ty == "TabState"),
        "expected $state<TabState> to bind tabState -> TabState, got {assigned:?}"
    );
    assert!(
        assigned
            .iter()
            .any(|(slot, ty)| slot == "rawEntry" && ty == "RawEntry"),
        "expected $state.raw<RawEntry> to bind rawEntry -> RawEntry, got {assigned:?}"
    );
    assert!(
        assigned
            .iter()
            .any(|(slot, ty)| slot == "splitRoot" && ty == "SplitNode"),
        "expected $derived<SplitNode | null> to bind splitRoot -> SplitNode, got {assigned:?}"
    );
    assert!(
        assigned
            .iter()
            .any(|(slot, ty)| slot == "deferredTabs" && ty == "ReadonlySet"),
        "expected $state<ReadonlySet<string>> to bind deferredTabs -> ReadonlySet, got {assigned:?}"
    );
    assert!(
        assigned.iter().any(|(slot, ty)| {
            slot == &format!("splitGroups{JS_BUILTIN_SLOT}") && ty == "Array"
        }),
        "expected $state<SplitGroup[]> to emit Array builtin slot, got {assigned:?}"
    );
    assert!(
        assigned.iter().any(|(slot, ty)| {
            slot == &format!("splitGroups{JS_ELEMENT_SLOT}") && ty == "SplitGroup"
        }),
        "expected $state<SplitGroup[]> to emit SplitGroup element slot, got {assigned:?}"
    );
    assert!(
        assigned
            .iter()
            .any(|(slot, ty)| slot == &format!("draft{JS_BUILTIN_SLOT}") && ty == "string"),
        "expected $state<string> to emit string builtin slot, got {assigned:?}"
    );
    // Explicit `: Type` annotation wins over rune generic type argument.
    assert!(
        assigned
            .iter()
            .any(|(slot, ty)| slot == "explicit" && ty == "RawEntry"),
        "expected explicit annotation to bind explicit -> RawEntry, got {assigned:?}"
    );
    assert!(
        !assigned
            .iter()
            .any(|(slot, ty)| slot == "explicit" && ty == "TabState"),
        "expected explicit annotation to take precedence over $state<TabState>, got {assigned:?}"
    );
}

#[test]
fn svelte5_transparent_rune_initializers_unwrap_inner_calls() {
    let source = r#"<script lang="ts">
interface SplitGroup {
  id: string;
}
interface Session {
  stop(): void;
}
interface Config {
  port: number;
}
declare function findGroupForPane(groups: SplitGroup[], id: string): SplitGroup | null;
declare function untrack<T>(v: T): T;
declare function createSession(): Session;
declare function makeConfig(): Config;

const activeGroup = $derived(findGroupForPane([], "a"));
let session = $state(untrack(createSession()));
let cfg = $state.raw(makeConfig());

function inspect() {
  const localGroup = $derived(findGroupForPane([], "b"));
  const localSession = $state(untrack(createSession()));
  const localCfg = $state.raw(makeConfig());
  return (
    activeGroup.id +
    cfg.port +
    String(session.stop()) +
    localGroup.id +
    localCfg.port +
    String(localSession.stop())
  );
}
</script>
"#;
    let ext = extract_file("src/TerminalPanel.svelte", source);

    let assigned_calls: Vec<(String, String)> = ext
        .references
        .iter()
        .filter(|r| r.kind == ReferenceKind::Call)
        .filter_map(|r| Some((r.assigned_to.clone()?, r.name.clone())))
        .collect();
    assert!(
        assigned_calls
            .iter()
            .any(|(var, callee)| var == "activeGroup" && callee == "findGroupForPane"),
        "expected module-level $derived(findGroupForPane(...)) to assign findGroupForPane, got {assigned_calls:?}"
    );
    assert!(
        assigned_calls
            .iter()
            .any(|(var, callee)| var == "session" && callee == "createSession"),
        "expected module-level $state(untrack(createSession())) to assign createSession, got {assigned_calls:?}"
    );
    assert!(
        assigned_calls
            .iter()
            .any(|(var, callee)| var == "cfg" && callee == "makeConfig"),
        "expected module-level $state.raw(makeConfig()) to assign makeConfig, got {assigned_calls:?}"
    );
    assert!(
        !assigned_calls.iter().any(|(_, callee)| matches!(
            callee.as_str(),
            "$derived" | "$state" | "raw" | "untrack"
        )),
        "expected transparent rune wrappers to not claim assigned_to, got {assigned_calls:?}"
    );

    let init_of = |name: &str| -> Vec<Option<String>> {
        ext.local_bindings
            .iter()
            .filter(|b| b.name == name)
            .map(|b| b.initializer.clone())
            .collect()
    };

    assert!(
        init_of("localGroup")
            .iter()
            .any(|i| i.as_deref() == Some("findGroupForPane")),
        "expected local $derived(findGroupForPane(...)) to record findGroupForPane, got {:?}",
        init_of("localGroup")
    );
    assert!(
        init_of("localSession")
            .iter()
            .any(|i| i.as_deref() == Some("createSession")),
        "expected local $state(untrack(createSession())) to record createSession, got {:?}",
        init_of("localSession")
    );
    assert!(
        init_of("localCfg")
            .iter()
            .any(|i| i.as_deref() == Some("makeConfig")),
        "expected local $state.raw(makeConfig()) to record makeConfig, got {:?}",
        init_of("localCfg")
    );
}

#[test]
fn svelte5_typed_props_destructuring_extracts_general_and_store_types() {
    let source = r#"<script lang="ts">
import type { Readable } from 'svelte/store';

interface TaskRun {
  id: string;
}
interface Item {
  label: string;
}
interface StoreState {
  ready: boolean;
}
interface ExtraProps {
  extra: TaskRun;
}
interface Props extends ExtraProps {
  run: TaskRun;
  items: Item[];
  title?: string;
  alias: TaskRun | null;
  store: Readable<StoreState>;
}

let { run, items, title = "", alias: renamedAlias = null, store, extra }: Props = $props();
</script>
"#;
    let ext = extract_file("src/PropsNamed.svelte", source);
    let assigned: Vec<(String, String)> = ext
        .references
        .iter()
        .filter(|r| {
            r.kind == ReferenceKind::Type
                && (r.enclosing_symbol.is_none()
                    || r.enclosing_symbol.as_deref() == Some("src/PropsNamed.svelte"))
        })
        .filter_map(|r| Some((r.assigned_to.clone()?, r.name.clone())))
        .collect();

    assert!(
        assigned
            .iter()
            .any(|(slot, ty)| slot == "run" && ty == "TaskRun"),
        "expected Props.run -> TaskRun, got {assigned:?}"
    );
    assert!(
        assigned
            .iter()
            .any(|(slot, ty)| slot == "renamedAlias" && ty == "TaskRun"),
        "expected renamed Props.alias -> TaskRun, got {assigned:?}"
    );
    assert!(
        assigned
            .iter()
            .any(|(slot, ty)| slot == "extra" && ty == "TaskRun"),
        "expected inherited ExtraProps.extra -> TaskRun, got {assigned:?}"
    );
    assert!(
        assigned
            .iter()
            .any(|(slot, ty)| slot == &format!("title{JS_BUILTIN_SLOT}") && ty == "string"),
        "expected Props.title -> string builtin slot, got {assigned:?}"
    );
    assert!(
        assigned
            .iter()
            .any(|(slot, ty)| slot == &format!("items{JS_ELEMENT_SLOT}") && ty == "Item"),
        "expected Props.items -> Item element slot, got {assigned:?}"
    );

    let inline_source = r#"<script lang="ts">
import type { Readable } from 'svelte/store';
interface TaskRun { id: string; }
interface StoreState { ready: boolean; }
let { run, store, active = true }: { run: TaskRun; store: Readable<StoreState>; active?: boolean } = $props();
</script>
"#;
    let inline_ext = extract_file("src/PropsInline.svelte", inline_source);
    let inline_assigned: Vec<(String, String)> = inline_ext
        .references
        .iter()
        .filter(|r| r.kind == ReferenceKind::Type)
        .filter_map(|r| Some((r.assigned_to.clone()?, r.name.clone())))
        .collect();

    assert!(
        inline_assigned
            .iter()
            .any(|(slot, ty)| slot == "run" && ty == "TaskRun"),
        "expected inline $props() run -> TaskRun, got {inline_assigned:?}"
    );
    assert!(
        inline_assigned
            .iter()
            .any(|(slot, ty)| slot == &format!("active{JS_BUILTIN_SLOT}") && ty == "boolean"),
        "expected inline $props() active -> boolean builtin slot, got {inline_assigned:?}"
    );
    assert!(
        inline_ext.svelte_store_payloads.iter().any(|p| {
            p.name == "store"
                && p.kind == SvelteStorePayloadKind::Binding
                && p.payload_type == "StoreState"
        }),
        "expected Readable<StoreState> store payload to be preserved, got {:?}",
        inline_ext.svelte_store_payloads
    );
}

#[test]
fn svelte_each_template_bindings_populate_element_of_for_items_not_indices() {
    let source = r#"<script lang="ts">
interface SplitGroup {
  id: string;
  label: string;
}
let splitGroups = $state<SplitGroup[]>([]);
</script>

{#each splitGroups as group, idx (group.id)}
  <span>{group.label} {idx.toString()}</span>
{/each}

{#each splitGroups.filter((g) => g.id !== "") as filtered}
  <span>{filtered.label}</span>
{/each}

{#each splitGroups as { id, label }, destructuredIdx}
  <span>{id.trim()} {label.trim()} {destructuredIdx.toFixed()}</span>
{/each}

{#each splitGroups ?? [] as fallbackItem}
  <span>{fallbackItem.label}</span>
{/each}

{#each splitGroups as _, underscoreIdx}
  <span>{underscoreIdx.toFixed()}</span>
{/each}

{#each splitGroups, indexOnly}
  <span>{indexOnly.toFixed()}</span>
{/each}
"#;
    let ext = extract_file("src/EachBindings.svelte", source);

    let elem_of = |name: &str| -> Vec<Option<String>> {
        ext.local_bindings
            .iter()
            .filter(|b| b.name == name)
            .map(|b| b.element_of.clone())
            .collect()
    };

    assert!(
        !elem_of("group").is_empty()
            && elem_of("group")
                .iter()
                .all(|e| e.as_deref() == Some("splitGroups")),
        "expected item `group` to have element_of = Some(\"splitGroups\"), got {:?}",
        elem_of("group")
    );
    assert!(
        !elem_of("filtered").is_empty()
            && elem_of("filtered")
                .iter()
                .all(|e| e.as_deref() == Some("splitGroups")),
        "expected filtered item to have element_of = Some(\"splitGroups\"), got {:?}",
        elem_of("filtered")
    );
    assert!(
        !elem_of("fallbackItem").is_empty()
            && elem_of("fallbackItem")
                .iter()
                .all(|e| e.as_deref() == Some("splitGroups")),
        "expected `splitGroups ?? []` item to have element_of = Some(\"splitGroups\"), got {:?}",
        elem_of("fallbackItem")
    );
    assert!(
        !elem_of("idx").is_empty() && elem_of("idx").iter().all(Option::is_none),
        "expected index `idx` to have element_of = None, got {:?}",
        elem_of("idx")
    );
    assert!(
        !elem_of("id").is_empty() && elem_of("id").iter().all(Option::is_none),
        "expected destructured `id` to have element_of = None, got {:?}",
        elem_of("id")
    );
    assert!(
        !elem_of("destructuredIdx").is_empty()
            && elem_of("destructuredIdx").iter().all(Option::is_none),
        "expected `destructuredIdx` to have element_of = None, got {:?}",
        elem_of("destructuredIdx")
    );
    assert!(
        !elem_of("underscoreIdx").is_empty()
            && elem_of("underscoreIdx").iter().all(Option::is_none),
        "expected `underscoreIdx` to have element_of = None, got {:?}",
        elem_of("underscoreIdx")
    );
    assert!(
        elem_of("indexOnly").iter().all(Option::is_none),
        "expected Svelte 5 no-as `indexOnly` to never carry element_of, got {:?}",
        elem_of("indexOnly")
    );
}
