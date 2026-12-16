//! Collection element propagation tests for TypeScript, JavaScript, TSX, and
//! Svelte `<script>` blocks across same-file collections, cross-file interface
//! and class fields, cross-file factory return types, element-preserving
//! chains, recursive interface depth guards, fail-closed shapes, and
//! incremental reuse invalidation.

use std::collections::BTreeMap;

use devmap_extract::extract_file;
use devmap_extract::model::Extraction;
use devmap_resolve::model::{ResolutionKind, ResolutionLimits, ResolutionResult, UnresolvedClass};
use devmap_resolve::Resolver;

fn resolve(files: &[(&str, &str)]) -> ResolutionResult {
    let extractions: Vec<Extraction> = files
        .iter()
        .map(|(path, source)| extract_file(path, source))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    resolver.resolve_all(&extractions).unwrap()
}

fn has_receiver_edge(resolution: &ResolutionResult, target_suffix: &str) -> bool {
    resolution.edges.iter().any(|edge| {
        edge.resolution
            .as_ref()
            .is_some_and(|r| r.kind() == ResolutionKind::ReceiverType)
            && edge.target_symbol.ends_with(target_suffix)
    })
}

fn receiver_edge_count(resolution: &ResolutionResult, target_suffix: &str) -> usize {
    resolution
        .edges
        .iter()
        .filter(|edge| {
            edge.resolution
                .as_ref()
                .is_some_and(|r| r.kind() == ResolutionKind::ReceiverType)
                && edge.target_symbol.ends_with(target_suffix)
        })
        .count()
}

fn unresolved_classes_for<'a>(
    resolution: &'a ResolutionResult,
    callee: &str,
    receiver: &str,
) -> Vec<&'a UnresolvedClass> {
    resolution
        .unresolved
        .iter()
        .filter(|row| row.callee_name == callee && row.receiver.as_deref() == Some(receiver))
        .map(|row| &row.class)
        .collect()
}

#[test]
fn same_file_for_of_callbacks_and_indexed_accesses_resolve_nominal_members() {
    // Mirrors `benchmarks/code_map_layout_bench.ts:L390-L403` plus array
    // callbacks and indexed accesses (`arr[i]`, `arr.at(i)`).
    let resolution = resolve(&[(
        "bench.ts",
        r#"
export interface LaidOutNode {
    id: string;
    x: number;
    y: number;
    radius: number;
}

export function extractCenters(nodes: readonly LaidOutNode[]) {
    let sum = 0;
    for (const n of nodes) {
        sum += n.x + n.y + n.radius;
    }
    nodes.forEach(node => {
        sum += node.x;
    });
    const first = nodes[0];
    const last = nodes.at(-1);
    const filtered = nodes.filter(node => node.radius > 0);
    return sum + first.x + last.y + filtered.length;
}
"#,
    )]);

    assert!(
        has_receiver_edge(&resolution, "::LaidOutNode.x"),
        "expected ReceiverType edge to LaidOutNode.x, edges: {:?}",
        resolution.edges
    );
    assert!(
        has_receiver_edge(&resolution, "::LaidOutNode.y"),
        "expected ReceiverType edge to LaidOutNode.y"
    );
    assert!(
        has_receiver_edge(&resolution, "::LaidOutNode.radius"),
        "expected ReceiverType edge to LaidOutNode.radius"
    );
    for (recv, prop) in [
        ("n", "x"),
        ("n", "y"),
        ("n", "radius"),
        ("node", "x"),
        ("node", "radius"),
        ("first", "x"),
        ("last", "y"),
    ] {
        let classes = unresolved_classes_for(&resolution, prop, recv);
        assert!(
            classes.is_empty(),
            "{recv}.{prop} should resolve with zero unresolved rows, got {classes:?}"
        );
    }
    // Collection-level method calls must remain classified as Builtin.
    for method in ["forEach", "filter", "at"] {
        let classes = unresolved_classes_for(&resolution, method, "nodes");
        assert!(
            !classes.is_empty(),
            "expected Builtin unresolved row for nodes.{method}"
        );
        for class in classes {
            assert!(
                matches!(class, UnresolvedClass::Builtin),
                "nodes.{method} must stay Builtin, got {class:?}"
            );
        }
    }
}

#[test]
fn cross_file_interface_field_collections_resolve_filter_and_nested_members() {
    let resolution = resolve(&[
        (
            "types.ts",
            r#"
export interface LaidOutNode {
    id: string;
    x: number;
    y: number;
    radius: number;
}

export interface LayoutModel {
    nodes: LaidOutNode[];
}

export interface CommunityGroup {
    members: readonly LaidOutNode[];
}
"#,
        ),
        (
            "nav.ts",
            r#"
import type { LayoutModel, CommunityGroup } from "./types";

export function findVisible(model: LayoutModel) {
    return model.nodes.filter(node => node.id.length > 0);
}

export function sortGroups(groups: CommunityGroup[]) {
    let acc = 0;
    for (const g of groups) {
        g.members.sort((a, b) => b.radius - a.radius);
        const members = g.members;
        for (let i = 0; i < members.length; i++) {
            const a = members[i];
            acc += a.x;
        }
    }
    return acc;
}
"#,
        ),
    ]);

    assert!(
        has_receiver_edge(&resolution, "types.ts::LaidOutNode.id"),
        "model.nodes.filter(node => node.id) should resolve to LaidOutNode.id, edges: {:?}",
        resolution.edges
    );
    assert!(
        has_receiver_edge(&resolution, "types.ts::LaidOutNode.radius"),
        "g.members.sort((a, b) => b.radius - a.radius) should resolve to LaidOutNode.radius, edges: {:?}",
        resolution.edges
    );
    assert!(
        has_receiver_edge(&resolution, "types.ts::LaidOutNode.x"),
        "const members = g.members; const a = members[i]; a.x should resolve to LaidOutNode.x, edges: {:?}",
        resolution.edges
    );
}

#[test]
fn cross_file_factory_return_and_element_preserving_chains_resolve() {
    let resolution = resolve(&[
        (
            "items.ts",
            r#"
export interface Item {
    id: string;
    label: string;
}

export function loadItems(): Item[] {
    return [];
}

export function loadSet(): ReadonlySet<Item> {
    return new Set();
}
"#,
        ),
        (
            "consumer.ts",
            r#"
import { loadItems, loadSet } from "./items";

export function run() {
    let out = "";
    for (const item of loadItems()) {
        out += item.id;
    }
    for (const item of loadItems().filter(Boolean).slice(0, 5).concat([])) {
        out += item.label;
    }
    for (const item of loadSet()) {
        out += item.id;
    }
    return out;
}
"#,
        ),
    ]);

    assert!(
        has_receiver_edge(&resolution, "items.ts::Item.id"),
        "expected ReceiverType edge to Item.id from loadItems() and loadSet()"
    );
    assert!(
        has_receiver_edge(&resolution, "items.ts::Item.label"),
        "expected ReceiverType edge to Item.label through .filter().slice().concat() chain, edges: {:?}",
        resolution.edges
    );
    for prop in ["id", "label"] {
        let classes = unresolved_classes_for(&resolution, prop, "item");
        assert!(
            classes.is_empty(),
            "item.{prop} should have zero unresolved rows, got {classes:?}"
        );
    }
}

#[test]
fn svelte_script_collection_element_propagation_resolves() {
    let resolution = resolve(&[
        (
            "types.ts",
            r#"
export interface DiffLine {
    content: string;
    lineNo: number;
}
"#,
        ),
        (
            "DiffViewer.svelte",
            r#"
<script lang="ts">
import type { DiffLine } from "./types";

export let lines: DiffLine[] = [];

const visible = lines.filter(line => line.content.length > 0);
let total = 0;
for (const line of visible) {
    total += line.lineNo;
}
</script>
<div>{total}</div>
"#,
        ),
    ]);

    assert!(
        has_receiver_edge(&resolution, "types.ts::DiffLine.content"),
        "Svelte <script> lines.filter(line => line.content) should resolve to DiffLine.content, edges: {:?}",
        resolution.edges
    );
    assert!(
        has_receiver_edge(&resolution, "types.ts::DiffLine.lineNo"),
        "Svelte <script> top-level for..of over filtered lines should resolve to DiffLine.lineNo, edges: {:?}",
        resolution.edges
    );
}

#[test]
fn recursive_interface_collection_terminates_and_resolves() {
    let resolution = resolve(&[(
        "tree.ts",
        r#"
export interface TreeNode {
    id: string;
    children: TreeNode[];
}

export function walk(root: TreeNode) {
    let acc = "";
    for (const child of root.children) {
        acc += child.id;
        for (const grand of child.children) {
            acc += grand.id;
        }
    }
    return acc;
}
"#,
    )]);

    assert!(
        has_receiver_edge(&resolution, "tree.ts::TreeNode.id"),
        "expected ReceiverType edge to TreeNode.id"
    );
    for recv in ["child", "grand"] {
        let classes = unresolved_classes_for(&resolution, "id", recv);
        assert!(
            classes.is_empty(),
            "{recv}.id should resolve to TreeNode.id with zero unresolved rows, got {classes:?}"
        );
    }
}

#[test]
fn fail_closed_on_unions_tuples_unawaited_promises_type_changing_chains_and_ambiguous_types() {
    let resolution = resolve(&[
        (
            "a.ts",
            r#"
export interface Alpha { id: string; }
export interface Beta { id: string; }
export interface Ambig { tag: string; }
export function loadAsync(): Promise<Alpha[]> { return Promise.resolve([]); }
export function loadAmbig(): Ambig[] { return []; }
"#,
        ),
        (
            "b.ts",
            r#"
export interface Ambig { tag: string; }
"#,
        ),
        (
            "consumer.ts",
            r#"
import type { Alpha, Beta } from "./a";
import { loadAsync, loadAmbig } from "./a";

export function check(
    unionArr: (Alpha | Beta)[],
    tupleVal: [Alpha, Beta],
    alphas: Alpha[],
) {
    for (const u of unionArr) {
        u.id;
    }
    for (const t of tupleVal) {
        t.id;
    }
    for (const p of loadAsync()) {
        p.id;
    }
    alphas.map(a => ({ id: a.id })).forEach(mapped => {
        mapped.id;
    });
    for (const amb of loadAmbig()) {
        amb.tag;
    }
}
"#,
        ),
    ]);

    // Only `a.id` inside `alphas.map(a => ...)` is valid (1 edge to Alpha.id).
    // `u.id`, `t.id`, `p.id`, `mapped.id` must NOT produce Alpha.id / Beta.id edges.
    assert_eq!(
        receiver_edge_count(&resolution, "a.ts::Alpha.id"),
        1,
        "only `a.id` inside `alphas.map` should resolve to Alpha.id; union, tuple, unawaited Promise, and post-.map must fail closed: {:?}",
        resolution.edges
    );
    assert_eq!(
        receiver_edge_count(&resolution, "a.ts::Beta.id"),
        0,
        "union/tuple must not produce Beta.id edges"
    );
    assert_eq!(
        receiver_edge_count(&resolution, "::Ambig.tag"),
        0,
        "non-unique cross-file Ambig must fail closed without an explicit import"
    );
}

#[test]
fn incremental_reuse_invalidates_when_imported_interface_field_element_type_changes() {
    let consumer_src = r#"
import type { Box } from "./model";

export function read(box: Box) {
    for (const item of box.items) {
        item.code;
    }
}
"#;
    let model_v1 = r#"
export interface ItemA { code: string; }
export interface ItemB { code: string; }
export interface Box { items: ItemA[]; }
"#;
    let model_v2 = r#"
export interface ItemA { code: string; }
export interface ItemB { code: string; }
export interface Box { items: ItemB[]; }
"#;

    let exts_v1 = vec![
        extract_file("model.ts", model_v1),
        extract_file("consumer.ts", consumer_src),
    ];
    let mut resolver_v1 = Resolver::new();
    resolver_v1.index_extractions(&exts_v1);
    let reuse_v1 = resolver_v1
        .resolve_all_with_limits_reusing(&exts_v1, ResolutionLimits::default(), BTreeMap::new())
        .unwrap();
    assert!(
        has_receiver_edge(&reuse_v1.result, "model.ts::ItemA.code"),
        "v1 should resolve item.code to ItemA.code"
    );

    // Now change model.ts so Box.items is ItemB[] while consumer.ts is unchanged.
    let exts_v2 = vec![
        extract_file("model.ts", model_v2),
        extract_file("consumer.ts", consumer_src),
    ];
    let mut resolver_v2 = Resolver::new();
    resolver_v2.index_extractions(&exts_v2);
    let reuse_v2 = resolver_v2
        .resolve_all_with_limits_reusing(&exts_v2, ResolutionLimits::default(), reuse_v1.produced)
        .unwrap();
    assert!(
        has_receiver_edge(&reuse_v2.result, "model.ts::ItemB.code"),
        "v2 must invalidate consumer.ts and resolve item.code to ItemB.code, edges: {:?}",
        reuse_v2.result.edges
    );
    assert!(
        !has_receiver_edge(&reuse_v2.result, "model.ts::ItemA.code"),
        "v2 must not retain stale ItemA.code edge"
    );
}
