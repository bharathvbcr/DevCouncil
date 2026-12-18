//! End-to-end resolution tests for Svelte 5 runes, `{#each}` template bindings,
//! `$props()` destructuring, and TypeScript object type alias fields.

use devmap_extract::extract_file;
use devmap_extract::model::Extraction;
use devmap_resolve::{ResolutionKind, Resolver};

fn resolve_files(files: &[(&str, &str)]) -> devmap_resolve::ResolutionResult {
    let extractions: Vec<Extraction> = files
        .iter()
        .map(|(path, body)| extract_file(path, body))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    resolver.resolve_all(&extractions).expect("resolution")
}

#[test]
fn resolves_chained_state_type_alias_derived_and_each_bindings() {
    let types_ts = r#"
export type Tab = {
  id: string;
  title: string;
};

export type TabState = {
  tabs: Tab[];
  activeId: string;
};

export type SplitGroup = {
  id: string;
  label: string;
};

export function findGroupForPane(groups: SplitGroup[], activeId: string): SplitGroup | null {
  return groups[0] ?? null;
}
"#;

    let panel_svelte = r#"<script lang="ts">
  import { untrack } from "svelte";
  import { findGroupForPane, type SplitGroup, type TabState } from "./types";

  let splitGroups = $state<SplitGroup[]>([]);
  let tabState = $state<TabState>(untrack(initialTabs));
  const activeId = $derived(tabState.activeId);
  const activeGroup = $derived(findGroupForPane(splitGroups, activeId));
  const groupId = $derived(activeGroup ? activeGroup.id : "");
</script>
{#each tabState.tabs as tab, idx (tab.id)}
  <span data-idx={idx}>{tab.title}</span>
{/each}
"#;

    let result = resolve_files(&[
        ("src/types.ts", types_ts),
        ("src/Panel.svelte", panel_svelte),
    ]);

    let rt_targets: Vec<&str> = result
        .edges
        .iter()
        .filter(|e| {
            e.source_file == "src/Panel.svelte"
                && e.resolution
                    .as_deref()
                    .is_some_and(|r| r.kind() == ResolutionKind::ReceiverType)
        })
        .map(|e| e.target_symbol.as_str())
        .collect();

    assert!(
        rt_targets.contains(&"src/types.ts::TabState.activeId"),
        "expected tabState.activeId -> TabState.activeId; got: {rt_targets:?}"
    );
    assert!(
        rt_targets.contains(&"src/types.ts::TabState.tabs"),
        "expected tabState.tabs -> TabState.tabs; got: {rt_targets:?}"
    );
    assert!(
        rt_targets.contains(&"src/types.ts::SplitGroup.id"),
        "expected activeGroup.id -> SplitGroup.id; got: {rt_targets:?}"
    );
    assert!(
        rt_targets.contains(&"src/types.ts::Tab.id"),
        "expected tab.id -> Tab.id inside {{#each}}; got: {rt_targets:?}"
    );
    assert!(
        rt_targets.contains(&"src/types.ts::Tab.title"),
        "expected tab.title -> Tab.title inside {{#each}}; got: {rt_targets:?}"
    );
}

#[test]
fn resolves_props_destructuring_backed_by_type_alias_across_script_and_template() {
    let config_ts = r#"
export type Config = {
  endpoint: string;
  timeoutMs: number;
};
"#;

    let comp_svelte = r#"<script lang="ts">
  import type { Config } from "./config";

  type Props = {
    config: Config;
  };

  let { config }: Props = $props();
  const url = $derived(config.endpoint);
</script>
<span>{config.timeoutMs}</span>
"#;

    let result = resolve_files(&[
        ("src/config.ts", config_ts),
        ("src/Comp.svelte", comp_svelte),
    ]);

    let rt_targets: Vec<&str> = result
        .edges
        .iter()
        .filter(|e| {
            e.source_file == "src/Comp.svelte"
                && e.resolution
                    .as_deref()
                    .is_some_and(|r| r.kind() == ResolutionKind::ReceiverType)
        })
        .map(|e| e.target_symbol.as_str())
        .collect();

    assert!(
        rt_targets.contains(&"src/config.ts::Config.endpoint"),
        "expected config.endpoint -> Config.endpoint in <script>; got: {rt_targets:?}"
    );
    assert!(
        rt_targets.contains(&"src/config.ts::Config.timeoutMs"),
        "expected config.timeoutMs -> Config.timeoutMs in template; got: {rt_targets:?}"
    );
}
