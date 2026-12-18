//! Unit tests for Svelte 5 rune typing and unwrapping, general typed `$props()`
//! destructuring, `{#each}` `element_of` propagation, and TypeScript object
//! type alias field extraction.

use devmap_extract::extract_file;
use devmap_extract::model::{
    ReferenceKind, SvelteStorePayloadKind, SymbolKind, JS_BUILTIN_SLOT, JS_ELEMENT_SLOT,
    JS_LITERAL_SLOT,
};

#[test]
fn svelte5_typed_runes_extract_nominal_builtin_and_collection_element_types() {
    let src = r#"<script lang="ts">
  type TabState = { tabs: Tab[]; activeId: string };
  type Tab = { id: string; title: string };
  type SplitNode = { id: string };

  let tabState = $state<TabState>(untrack(initialTabs));
  let rawState = $state.raw<TabState>(initialTabs);
  const splitRoot = $derived<SplitNode | null>(activeGroup?.tree ?? null);
  let tabs = $state<Tab[]>([]);
  let rawTabs = $state.raw<ReadonlySet<Tab>>(new Set());
  let label = $state<string | null>(null);
  let draft = $state("");
  let tagSet = $state(new Set<Tab>());
</script>
"#;
    let ext = extract_file("src/Panel.svelte", src);

    let has_type_ref = |target: &str, ty: &str| {
        ext.references.iter().any(|r| {
            r.kind == ReferenceKind::Type
                && r.assigned_to.as_deref() == Some(target)
                && r.name == ty
        })
    };

    assert!(
        has_type_ref("tabState", "TabState"),
        "expected $state<TabState> to bind tabState -> TabState; refs: {:?}",
        ext.references
            .iter()
            .filter(|r| r.kind == ReferenceKind::Type && r.assigned_to.is_some())
            .collect::<Vec<_>>()
    );
    assert!(
        has_type_ref("rawState", "TabState"),
        "expected $state.raw<TabState> to bind rawState -> TabState"
    );
    assert!(
        has_type_ref("splitRoot", "SplitNode"),
        "expected $derived<SplitNode | null> to bind splitRoot -> SplitNode"
    );
    assert!(
        has_type_ref(&format!("tabs{JS_BUILTIN_SLOT}"), "Array"),
        "expected $state<Tab[]> to emit Array builtin slot"
    );
    assert!(
        has_type_ref(&format!("tabs{JS_ELEMENT_SLOT}"), "Tab"),
        "expected $state<Tab[]> to emit Tab element slot"
    );
    assert!(
        has_type_ref(&format!("rawTabs{JS_ELEMENT_SLOT}"), "Tab"),
        "expected $state.raw<ReadonlySet<Tab>> to emit Tab element slot"
    );
    assert!(
        has_type_ref(&format!("label{JS_BUILTIN_SLOT}"), "string"),
        "expected $state<string | null> to emit string builtin slot"
    );
    assert!(
        has_type_ref(&format!("draft{JS_LITERAL_SLOT}"), "string"),
        "expected $state(\"\") to unwrap literal initializer"
    );
    assert!(
        has_type_ref(&format!("tagSet{JS_ELEMENT_SLOT}"), "Tab"),
        "expected $state(new Set<Tab>()) to unwrap collection constructor element"
    );
}

#[test]
fn svelte5_transparent_rune_wrappers_unwrap_initializer_calls() {
    let src = r#"<script lang="ts">
  function render() {
    const activeGroup = $derived(findGroupForPane(splitGroups, activeId));
    let stateVal = $state(buildState(1));
    let rawVal = $state.raw(buildRaw(2));
    let tracked = $state(untrack(buildTracked()));
    return [activeGroup.id, stateVal.name, rawVal.code, tracked.flag];
  }
</script>
"#;
    let ext = extract_file("src/Panel.svelte", src);

    let init_for = |name: &str| -> Option<&str> {
        ext.local_bindings
            .iter()
            .find(|b| b.name == name && b.initializer.is_some())
            .and_then(|b| b.initializer.as_deref())
    };

    assert_eq!(
        init_for("activeGroup"),
        Some("findGroupForPane"),
        "expected $derived(findGroupForPane(...)) to unwrap to findGroupForPane; bindings: {:?}",
        ext.local_bindings
    );
    assert_eq!(init_for("stateVal"), Some("buildState"));
    assert_eq!(init_for("rawVal"), Some("buildRaw"));
    assert_eq!(init_for("tracked"), Some("buildTracked"));
}

#[test]
fn svelte5_props_destructuring_extracts_general_types_and_preserves_stores() {
    let src = r#"<script lang="ts">
  import type { Readable } from "svelte/store";
  type Props = {
    config: Config;
    items: Tab[];
    alias?: Service | null;
    title: string;
    store: Readable<StorePayload>;
  };
  let { config, items, alias: renamed = null, title, store }: Props = $props();
</script>
"#;
    let ext = extract_file("src/PropsAlias.svelte", src);

    let has_type_ref = |target: &str, ty: &str| {
        ext.references.iter().any(|r| {
            r.kind == ReferenceKind::Type
                && r.assigned_to.as_deref() == Some(target)
                && r.name == ty
        })
    };

    assert!(
        has_type_ref("config", "Config"),
        "expected Props.config -> Config on destructured $props(); refs: {:?}",
        ext.references
            .iter()
            .filter(|r| r.kind == ReferenceKind::Type && r.assigned_to.is_some())
            .collect::<Vec<_>>()
    );
    assert!(has_type_ref(&format!("items{JS_ELEMENT_SLOT}"), "Tab"));
    assert!(has_type_ref(&format!("items{JS_BUILTIN_SLOT}"), "Array"));
    assert!(has_type_ref("renamed", "Service"));
    assert!(has_type_ref(&format!("title{JS_BUILTIN_SLOT}"), "string"));

    // Inline object type form + Readable<T> store payload preservation.
    let inline_src = r#"<script lang="ts">
  import type { Readable } from "svelte/store";
  let { run, rows, store }: { run: TaskRun; rows: Row[]; store: Readable<StorePayload> } = $props();
</script>
"#;
    let inline_ext = extract_file("src/PropsInline.svelte", inline_src);
    assert!(inline_ext.references.iter().any(|r| {
        r.kind == ReferenceKind::Type
            && r.assigned_to.as_deref() == Some("run")
            && r.name == "TaskRun"
    }));
    assert!(inline_ext.references.iter().any(|r| {
        r.kind == ReferenceKind::Type
            && r.assigned_to.as_deref() == Some(&format!("rows{JS_ELEMENT_SLOT}"))
            && r.name == "Row"
    }));
    assert!(inline_ext.svelte_store_payloads.iter().any(|p| {
        p.name == "store"
            && p.kind == SvelteStorePayloadKind::Binding
            && p.payload_type == "StorePayload"
    }));
}

#[test]
fn svelte_each_propagates_element_of_to_item_only_not_index_or_non_loop_locals() {
    let src = r#"<script lang="ts">
  let rows: Row[] = [];
</script>
{#each tabState.tabs as tab, idx (tab.id)}
  {@const label = tab.title}
  <span>{tab.title} {idx} {label}</span>
{/each}
{#each rows as row}
  <span>{row.name}</span>
{/each}
{#each rows, bareIdx}
  <span>{bareIdx}</span>
{/each}
"#;
    let ext = extract_file("src/Each.svelte", src);

    let tab_bindings: Vec<_> = ext
        .local_bindings
        .iter()
        .filter(|b| b.name == "tab")
        .collect();
    assert!(
        !tab_bindings.is_empty()
            && tab_bindings
                .iter()
                .all(|b| b.element_of.as_deref() == Some("tabState.tabs")),
        "expected every `tab` binding to carry element_of = Some(\"tabState.tabs\"), got: {tab_bindings:?}"
    );

    let row_bindings: Vec<_> = ext
        .local_bindings
        .iter()
        .filter(|b| b.name == "row")
        .collect();
    assert!(
        !row_bindings.is_empty()
            && row_bindings
                .iter()
                .all(|b| b.element_of.as_deref() == Some("rows")),
        "expected every `row` binding to carry element_of = Some(\"rows\"), got: {row_bindings:?}"
    );

    // Guardrail: index parameters and non-loop template locals must NOT get element_of.
    for non_elem in ["idx", "label", "bareIdx"] {
        let bad: Vec<_> = ext
            .local_bindings
            .iter()
            .filter(|b| b.name == non_elem && b.element_of.is_some())
            .collect();
        assert!(
            bad.is_empty(),
            "expected `{non_elem}` to have element_of == None, got: {bad:?}"
        );
    }
}

#[test]
fn ts_object_type_alias_emits_field_symbols_and_field_types_without_anonymous_false_positives() {
    let src = r#"
export type Tab = {
  id: string;
  title: string;
};

export type TabState = {
  tabs: Tab[];
  active: Tab | null;
};

type PrivateAlias = {
  owner: Tab;
};

// Guardrails: anonymous inline object types must NOT emit Field symbols.
export function takeInline(arg: { ephemeral: string }): { retVal: number } {
  return { retVal: arg.ephemeral.length };
}

export type Intersected = { left: string } & { right: number };

export type Nested = {
  outer: {
    innerOnly: string;
  };
};
"#;
    let ext = extract_file("src/tabs.ts", src);

    let fields: Vec<(&str, Option<&str>, bool)> = ext
        .symbols
        .iter()
        .filter(|s| s.kind == SymbolKind::Field)
        .map(|s| {
            (
                s.qualified_name.as_str(),
                s.parent_symbol.as_deref(),
                s.is_exported,
            )
        })
        .collect();

    assert!(
        fields.contains(&("src/tabs.ts::Tab.id", Some("src/tabs.ts::Tab"), true)),
        "expected Tab.id field symbol; got: {fields:?}"
    );
    assert!(fields.contains(&("src/tabs.ts::Tab.title", Some("src/tabs.ts::Tab"), true)));
    assert!(fields.contains(&(
        "src/tabs.ts::TabState.tabs",
        Some("src/tabs.ts::TabState"),
        true
    )));
    assert!(fields.contains(&(
        "src/tabs.ts::TabState.active",
        Some("src/tabs.ts::TabState"),
        true
    )));
    assert!(fields.contains(&(
        "src/tabs.ts::PrivateAlias.owner",
        Some("src/tabs.ts::PrivateAlias"),
        false
    )));
    assert!(fields.contains(&(
        "src/tabs.ts::Nested.outer",
        Some("src/tabs.ts::Nested"),
        true
    )));

    // Guardrail: none of the anonymous inline object_type members may emit Field symbols.
    for forbidden in ["ephemeral", "retVal", "left", "right", "innerOnly"] {
        assert!(
            !ext.symbols
                .iter()
                .any(|s| s.kind == SymbolKind::Field && s.name == forbidden),
            "forbidden anonymous object_type field `{forbidden}` emitted: {fields:?}"
        );
    }

    // FieldType reference for TabState.active -> Tab
    assert!(
        ext.references.iter().any(|r| {
            r.kind == ReferenceKind::Type
                && r.enclosing_symbol.as_deref() == Some("src/tabs.ts::TabState")
                && r.assigned_to.as_deref() == Some("active")
                && r.name == "Tab"
        }),
        "expected FieldType reference TabState.active -> Tab"
    );

    // Collection element slot for TabState.tabs -> Tab
    assert!(
        ext.references.iter().any(|r| {
            r.kind == ReferenceKind::Type
                && r.enclosing_symbol.as_deref() == Some("src/tabs.ts::TabState")
                && r.assigned_to.as_deref() == Some(&format!("tabs{JS_ELEMENT_SLOT}"))
                && r.name == "Tab"
        }),
        "expected JS_ELEMENT_SLOT reference TabState.tabs -> Tab"
    );
}
