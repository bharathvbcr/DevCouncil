//! Extraction tests for JS/TS/Svelte collection element type propagation.

use devmap_extract::extract_file;
use devmap_extract::model::{ReferenceKind, JS_BUILTIN_SLOT, JS_ELEMENT_SLOT};

fn element_bindings(source: &str, path: &str) -> Vec<(String, String)> {
    let ext = extract_file(path, source);
    ext.references
        .into_iter()
        .filter(|r| r.kind == ReferenceKind::Type)
        .filter_map(|r| {
            let target = r.assigned_to?;
            target
                .strip_suffix(JS_ELEMENT_SLOT)
                .map(|base| (base.to_string(), r.name))
        })
        .collect()
}

fn builtin_bindings(source: &str, path: &str) -> Vec<(String, String)> {
    let ext = extract_file(path, source);
    ext.references
        .into_iter()
        .filter(|r| r.kind == ReferenceKind::Type)
        .filter_map(|r| {
            let target = r.assigned_to?;
            target
                .strip_suffix(JS_BUILTIN_SLOT)
                .map(|base| (base.to_string(), r.name))
        })
        .collect()
}

#[test]
fn ts_collection_annotations_emit_element_slot_and_preserve_builtin_slot() {
    let source = r#"
interface LaidOutNode {
    x: number;
    y: number;
    radius: number;
}

class Graph {
    private nodes: readonly LaidOutNode[] = [];
    private seen: Set<LaidOutNode> = new Set();
    private nullable: Array<LaidOutNode> | null = null;
}

export function process(
    a: readonly LaidOutNode[],
    b: LaidOutNode[],
    c: Array<LaidOutNode>,
    d: ReadonlyArray<LaidOutNode>,
    e: Set<LaidOutNode>,
    f: ReadonlySet<LaidOutNode>,
    g: LaidOutNode[] | null,
    h: (LaidOutNode | undefined)[],
) {
    const localArr: LaidOutNode[] = [];
    const localSet: Set<LaidOutNode> = new Set();
}
"#;
    let elems = element_bindings(source, "sample.ts");
    for target in [
        "this.nodes",
        "this.seen",
        "this.nullable",
        "a",
        "b",
        "c",
        "d",
        "e",
        "f",
        "g",
        "h",
        "localArr",
        "localSet",
    ] {
        assert!(
            elems
                .iter()
                .any(|(t, ty)| t == target && ty == "LaidOutNode"),
            "expected element binding ({target}, LaidOutNode) in {elems:?}"
        );
    }

    // JS_BUILTIN_SLOT must still be emitted for array annotations.
    let builtins = builtin_bindings(source, "sample.ts");
    for target in ["this.nodes", "a", "b", "g", "localArr"] {
        assert!(
            builtins.iter().any(|(t, ty)| t == target && ty == "Array"),
            "expected builtin binding ({target}, Array) in {builtins:?}"
        );
    }
}

#[test]
fn ts_unsafe_and_generic_collection_annotations_fail_closed() {
    let source = r#"
interface Foo { x: number; }
interface Bar { y: number; }

export function unsafeCases<T>(
    unionArr: (Foo | Bar)[],
    tupleVal: [Foo, Bar],
    interArr: (Foo & Bar)[],
    objArr: { x: number }[],
    anyArr: any[],
    unknownArr: unknown[],
    primArr: string[],
    genericArr: T[],
    genericSet: Set<T>,
    nestedArr: Foo[][],
) {
    const mapVal: Map<string, Foo> = new Map();
    const recVal: Record<string, Foo> = {};
}
"#;
    let elems = element_bindings(source, "unsafe.ts");
    assert!(
        elems.is_empty(),
        "unsafe/ambiguous/generic collections must emit no element bindings, got {elems:?}"
    );
}

#[test]
fn ts_for_of_callback_and_indexed_bindings_set_element_of() {
    let source = r#"
interface LaidOutNode {
    id: string;
    x: number;
    y: number;
    radius: number;
}

export function extractCenters(nodes: readonly LaidOutNode[]) {
    for (const n of nodes) {
        const rx = n.x - n.radius;
    }
    const sorted = [...nodes].sort((a, b) => a.radius - b.radius);
    const filtered = nodes.filter(item => item.radius > 0);
    const first = nodes[0];
    const second = nodes.at(1);
    return [first.id, second.id, sorted, filtered];
}
"#;
    let ext = extract_file("bench.ts", source);
    for (binding_name, expected_coll) in [
        ("n", "nodes"),
        ("a", "nodes"),
        ("b", "nodes"),
        ("item", "nodes"),
        ("first", "nodes"),
        ("second", "nodes"),
    ] {
        assert!(
            ext.local_bindings
                .iter()
                .any(|b| b.name == binding_name && b.element_of.as_deref() == Some(expected_coll)),
            "expected LocalBinding(name={binding_name}, element_of=Some({expected_coll})) in {:?}",
            ext.local_bindings
        );
    }
}

#[test]
fn ts_for_in_and_shadowed_collection_do_not_set_element_of() {
    let source = r#"
interface LaidOutNode {
    id: string;
}

export function guarded(nodes: readonly LaidOutNode[]) {
    for (const k in nodes) {
        k.toString();
    }
    {
        const nodes = getOther();
        for (const shadowed of nodes) {
            shadowed.id;
        }
    }
    nodes.forEach((el, idx) => {
        idx.toFixed();
    });
}
"#;
    let ext = extract_file("guarded.ts", source);
    for forbidden in ["k", "shadowed", "idx"] {
        assert!(
            !ext.local_bindings
                .iter()
                .any(|b| b.name == forbidden && b.element_of.is_some()),
            "binding {forbidden} must not have element_of set: {:?}",
            ext.local_bindings
        );
    }
}
