//! End-to-end resolution tests for same-file JS/TS/Svelte collection element
//! type propagation.

use devmap_extract::extract_file;
use devmap_extract::model::{EdgeKind, Extraction};
use devmap_resolve::model::{Resolution, ResolutionResult, UnresolvedClass};
use devmap_resolve::Resolver;

fn resolve(files: &[(&str, &str)]) -> ResolutionResult {
    let extractions: Vec<Extraction> = files
        .iter()
        .map(|(path, body)| extract_file(path, body))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    resolver.resolve_all(&extractions).expect("resolution")
}

fn receiver_type_targets(result: &ResolutionResult, from: &str) -> Vec<String> {
    let mut targets: Vec<String> = result
        .edges
        .iter()
        .filter(|edge| {
            edge.source_symbol == from
                && matches!(edge.edge_kind, EdgeKind::Calls | EdgeKind::References)
                && matches!(
                    edge.resolution.as_deref(),
                    Some(Resolution::ReceiverType { .. })
                )
        })
        .map(|edge| edge.target_symbol.clone())
        .collect();
    targets.sort();
    targets.dedup();
    targets
}

#[test]
fn ts_for_of_on_readonly_array_resolves_laid_out_node_fields() {
    let graph_payload = r#"
export interface LaidOutNode {
    id: string;
    x: number;
    y: number;
    radius: number;
    label: string;
    colorIndex: number;
}
"#;
    let bench = r#"
import type { LaidOutNode } from "./graphPayload";

export function extractCenters(nodes: readonly LaidOutNode[]) {
    let total = 0;
    for (const n of nodes) {
        total += n.x + n.y + n.radius;
    }
    return total;
}
"#;
    let result = resolve(&[
        ("src/graphPayload.ts", graph_payload),
        ("src/bench.ts", bench),
    ]);
    let targets = receiver_type_targets(&result, "src/bench.ts::extractCenters");
    for expected in [
        "src/graphPayload.ts::LaidOutNode.x",
        "src/graphPayload.ts::LaidOutNode.y",
        "src/graphPayload.ts::LaidOutNode.radius",
    ] {
        assert!(
            targets.iter().any(|t| t == expected),
            "expected ReceiverType edge to {expected}, got {targets:?}"
        );
    }
    let uninferred: Vec<_> = result
        .unresolved
        .iter()
        .filter(|u| {
            u.class == UnresolvedClass::UninferredReceiver && u.receiver.as_deref() == Some("n")
        })
        .collect();
    assert!(
        uninferred.is_empty(),
        "expected zero uninferred_receiver rows for n, got {uninferred:?}"
    );
}

#[test]
fn ts_callbacks_and_indexed_reads_resolve_element_members_while_keeping_array_builtins() {
    let source = r#"
export interface FleetRow {
    id: string;
    score: number;
    active: boolean;
    label(): string;
}

export function inspectFleet(rows: FleetRow[], extra: Set<FleetRow>) {
    const sorted = rows.sort((a, b) => b.score - a.score);
    const active = rows.filter(r => r.active);
    const names = rows.map(r => r.label());
    const found = rows.find(r => r.id === "x");
    const hasAny = rows.some(r => r.score > 0);
    const allOk = rows.every(r => r.active);
    const flat = rows.flatMap(r => [r.id]);
    extra.forEach(item => {
        item.label();
    });
    const first = rows[0];
    const second = rows.at(1);
    return [first.id, second.score, sorted, active, names, found, hasAny, allOk, flat];
}
"#;
    let result = resolve(&[("src/fleet.ts", source)]);
    let targets = receiver_type_targets(&result, "src/fleet.ts::inspectFleet");
    for expected in [
        "src/fleet.ts::FleetRow.id",
        "src/fleet.ts::FleetRow.score",
        "src/fleet.ts::FleetRow.active",
        "src/fleet.ts::FleetRow.label",
    ] {
        assert!(
            targets.iter().any(|t| t == expected),
            "expected ReceiverType edge to {expected}, got {targets:?}"
        );
    }

    // Collection methods on rows/extra must still classify as Builtin.
    for method in [
        "sort", "filter", "map", "find", "some", "every", "flatMap", "forEach", "at",
    ] {
        assert!(
            result
                .unresolved
                .iter()
                .any(|u| { u.callee_name == method && u.class == UnresolvedClass::Builtin }),
            "expected {method} to remain classified as Builtin in {:?}",
            result.unresolved
        );
    }
}

#[test]
fn svelte_script_lang_ts_propagates_collection_element_types() {
    let svelte = r#"
<script lang="ts">
    interface FleetRow {
        id: string;
        score: number;
    }

    let rows: FleetRow[] = [];
    const top = rows[0];
    const topId = top.id;
    const high = rows.filter(r => r.score > 10);

    function sumScores() {
        let total = 0;
        for (const row of rows) {
            total += row.score;
        }
        return total;
    }
</script>
<div>{topId}</div>
"#;
    let result = resolve(&[("src/Fleet.svelte", svelte)]);
    let all_receiver_targets: Vec<String> = result
        .edges
        .iter()
        .filter(|e| {
            matches!(
                e.resolution.as_deref(),
                Some(Resolution::ReceiverType { .. })
            )
        })
        .map(|e| e.target_symbol.clone())
        .collect();
    for expected in [
        "src/Fleet.svelte::FleetRow.id",
        "src/Fleet.svelte::FleetRow.score",
    ] {
        assert!(
            all_receiver_targets.iter().any(|t| t == expected),
            "expected Svelte ReceiverType edge to {expected}, got {all_receiver_targets:?}"
        );
    }
}

#[test]
fn union_tuple_and_generic_collections_fail_closed_with_zero_false_edges() {
    let source = r#"
export interface Alpha {
    tag: string;
}

export interface Beta {
    tag: string;
}

export function ambiguous<T>(
    unionItems: (Alpha | Beta)[],
    tupleItems: [Alpha, Beta],
    genericItems: T[],
) {
    for (const u of unionItems) {
        u.tag;
    }
    const t0 = tupleItems[0];
    t0.tag;
    genericItems.forEach(g => {
        g.tag;
    });
}
"#;
    let result = resolve(&[("src/ambiguous.ts", source)]);
    let targets = receiver_type_targets(&result, "src/ambiguous.ts::ambiguous");
    assert!(
        targets.is_empty(),
        "union/tuple/generic collections must emit zero ReceiverType edges, got {targets:?}"
    );
}

#[test]
fn lexical_shadowing_blocks_outer_collection_element_type() {
    let source = r#"
export interface Alpha {
    code: string;
}

export interface Beta {
    code: string;
}

export function shadowed(items: Alpha[], other: Beta[]) {
    for (const x of items) {
        x.code;
    }
    {
        const items = getUnknown();
        for (const y of items) {
            y.code;
        }
    }
    for (const z of other) {
        z.code;
    }
}
"#;
    let result = resolve(&[("src/shadow.ts", source)]);
    let targets = receiver_type_targets(&result, "src/shadow.ts::shadowed");
    assert!(
        targets.iter().any(|t| t == "src/shadow.ts::Alpha.code"),
        "expected Alpha.code edge, got {targets:?}"
    );
    assert!(
        targets.iter().any(|t| t == "src/shadow.ts::Beta.code"),
        "expected Beta.code edge, got {targets:?}"
    );
    // `y` is bound to shadowed untyped `items` and must remain uninferred_receiver.
    assert!(
        result.unresolved.iter().any(|u| {
            u.class == UnresolvedClass::UninferredReceiver
                && u.receiver.as_deref() == Some("y")
                && u.callee_name == "code"
        }),
        "expected shadowed y.code to remain uninferred_receiver, got {:?}",
        result.unresolved
    );
}

#[test]
fn class_field_collections_and_sibling_scopes_resolve_accurately() {
    let source = r#"
export interface TaskItem {
    title: string;
    run(): void;
}

export interface OtherItem {
    label: string;
}

export class Runner {
    private tasks: readonly TaskItem[] = [];
    private active = new Set<TaskItem>();

    execute(others: OtherItem[]) {
        for (const x of this.tasks) {
            x.run();
        }
        this.active.forEach(t => {
            t.title;
        });
        for (const x of others) {
            x.label;
        }
        const first = this.tasks[0];
        return first.title;
    }
}
"#;
    let result = resolve(&[("src/runner.ts", source)]);
    let targets = receiver_type_targets(&result, "src/runner.ts::Runner.execute");
    for expected in [
        "src/runner.ts::TaskItem.run",
        "src/runner.ts::TaskItem.title",
        "src/runner.ts::OtherItem.label",
    ] {
        assert!(
            targets.iter().any(|t| t == expected),
            "expected ReceiverType edge to {expected}, got {targets:?}"
        );
    }
}

const MODEL: &str = r#"
export interface LaidOutNode { id: string; x: number; y: number; radius: number; }
export interface Other { id: string; }
export interface LayoutModel { nodes: LaidOutNode[]; tags: string[]; }
export interface CommunityGroup { members: readonly LaidOutNode[]; }
"#;

#[test]
fn a_collection_field_of_a_typed_name_types_its_elements_across_files() {
    let result = resolve(&[
        ("types.ts", MODEL),
        (
            "nav.ts",
            r#"
import type { LayoutModel, CommunityGroup } from "./types";
export function visible(model: LayoutModel) { return model.nodes.filter(node => node.id.length > 0); }
export function sorted(g: CommunityGroup) { return [...g.members].sort((a, b) => b.radius - a.radius); }
export function loop(model: LayoutModel) { let t = 0; for (const n of model.nodes) { t += n.x; } return t; }
export function first(model: LayoutModel) { const n = model.nodes[0]; return n.y; }
export function local() { const model: LayoutModel = load(); for (const n of model.nodes) { use(n.x); } }
"#,
        ),
    ]);
    for (from, field) in [
        ("visible", "id"),
        ("sorted", "radius"),
        ("loop", "x"),
        ("first", "y"),
        ("local", "x"),
    ] {
        let targets = receiver_type_targets(&result, &format!("nav.ts::{from}"));
        assert!(
            targets.contains(&format!("types.ts::LaidOutNode.{field}")),
            "{from}: {targets:?}"
        );
    }
}

#[test]
fn a_collection_field_of_a_shadowed_or_untyped_name_types_nothing() {
    let result = resolve(&[
        ("types.ts", MODEL),
        (
            "bad.ts",
            r#"
import type { LayoutModel } from "./types";
export function loops(model: LayoutModel, xs: any[]) { for (const model of xs) { for (const n of model.nodes) { use(n.x); } } }
export function inner(model: LayoutModel) { { const model = other(); for (const n of model.nodes) { use(n.x); } } }
export function callback(model: LayoutModel, xs: any[]) { xs.forEach(model => { model.nodes.forEach(n => n.x); }); }
export function destructured(model: LayoutModel, xs: any) { const { model: m } = xs; { const { model } = xs; for (const n of model.nodes) { use(n.x); } } }
export function strings(model: LayoutModel) { for (const n of model.tags) { use(n.x); } }
export function mapped(model: LayoutModel) { for (const n of model.nodes.map(wrap)) { use(n.x); } }
export function deeper(model: any) { for (const n of model.layout.nodes) { use(n.x); } }
"#,
        ),
    ]);
    for from in [
        "loops",
        "inner",
        "callback",
        "destructured",
        "strings",
        "mapped",
        "deeper",
    ] {
        let targets = receiver_type_targets(&result, &format!("bad.ts::{from}"));
        assert!(
            !targets
                .iter()
                .any(|target| target.contains("LaidOutNode.x")),
            "{from}: {targets:?}"
        );
    }
}

/// A module constant is a symbol of its file. Reading it out of a collection
/// field must not make the names that use it look like a local's.
#[test]
fn a_module_constant_read_out_of_a_field_keeps_the_references_to_it() {
    let result = resolve(&[
        ("types.ts", MODEL),
        (
            "main.ts",
            r#"
import type { LayoutModel } from "./types";
const model: LayoutModel = build();
const bad = [];
const entry = process.argv[1];
const first = model.nodes[0];
if (entry !== undefined && check(first)) { run(entry); }
"#,
        ),
    ]);
    for name in ["entry", "first"] {
        let target = format!("main.ts::{name}");
        assert!(
            result
                .edges
                .iter()
                .any(|edge| edge.edge_kind == EdgeKind::References && edge.target_symbol == target),
            "{name}: {:#?}",
            result.edges
        );
    }
}
