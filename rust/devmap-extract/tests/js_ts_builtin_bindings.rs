use devmap_extract::extract_file;
use devmap_extract::model::{ReferenceKind, JS_BUILTIN_SLOT, JS_LITERAL_SLOT};

fn type_bindings(source: &str, path: &str) -> Vec<(String, String)> {
    let ext = extract_file(path, source);
    ext.references
        .into_iter()
        .filter(|r| r.kind == ReferenceKind::Type)
        .filter_map(|r| r.assigned_to.map(|target| (target, r.name)))
        .collect()
}

fn constructor_bindings(source: &str, path: &str) -> Vec<(String, String)> {
    let ext = extract_file(path, source);
    ext.references
        .into_iter()
        .filter(|r| r.kind == ReferenceKind::Constructor)
        .filter_map(|r| r.assigned_to.map(|target| (target, r.name)))
        .collect()
}

#[test]
fn ts_array_and_container_generic_annotations_bind_assigned_to() {
    let bindings = type_bindings(
        r#"
export function run(
    rows: readonly Row[],
    collapsed: ReadonlySet<string>,
    lookup: Map<string, number>,
    label: string,
    count: number | null,
    ambiguous: string | number,
) {
    const items: string[] = [];
    const seen: Set<string> = new Set();
    const table: ReadonlyMap<string, Row> = new Map();
    const mapping: Record<string, number> = {};
    const weak: WeakMap<object, string> = new WeakMap();
    const weakSet: WeakSet<object> = new WeakSet();
    const arr: Array<Row> = [];
    const roArr: ReadonlyArray<Row> = [];
    const nullable: string[] | undefined = undefined;
    const union: Foo | Bar = get();
}
"#,
        "sample.ts",
    );

    let rows_slot = format!("rows{JS_BUILTIN_SLOT}");
    let label_slot = format!("label{JS_BUILTIN_SLOT}");
    let count_slot = format!("count{JS_BUILTIN_SLOT}");
    let items_slot = format!("items{JS_BUILTIN_SLOT}");
    let nullable_slot = format!("nullable{JS_BUILTIN_SLOT}");

    for (target, expected_type) in [
        (rows_slot.as_str(), "Array"),
        ("collapsed", "ReadonlySet"),
        ("lookup", "Map"),
        (label_slot.as_str(), "string"),
        (count_slot.as_str(), "number"),
        (items_slot.as_str(), "Array"),
        ("seen", "Set"),
        ("table", "ReadonlyMap"),
        ("mapping", "Record"),
        ("weak", "WeakMap"),
        ("weakSet", "WeakSet"),
        ("arr", "Array"),
        ("roArr", "ReadonlyArray"),
        (nullable_slot.as_str(), "Array"),
    ] {
        assert!(
            bindings
                .iter()
                .any(|(t, ty)| t == target && ty == expected_type),
            "expected ({target}, {expected_type}) in {bindings:?}"
        );
    }

    // Type arguments must not bind the container owner.
    assert!(
        !bindings.iter().any(|(t, ty)| t == "rows" && ty == "Row"),
        "element type Row must not bind array parameter rows: {bindings:?}"
    );
    assert!(
        !bindings.iter().any(|(t, ty)| t == "table" && ty == "Row"),
        "value type Row must not bind ReadonlyMap variable table: {bindings:?}"
    );

    // Multi-type unions must not bind.
    assert!(
        !bindings.iter().any(|(t, _)| t.starts_with("ambiguous")),
        "multi-type union parameter must not bind: {bindings:?}"
    );
    assert!(
        !bindings.iter().any(|(t, _)| t.starts_with("union")),
        "multi-type union variable must not bind: {bindings:?}"
    );
}

#[test]
fn ts_class_field_annotations_and_initializers_bind_this_field() {
    let source = r#"
export class Tracker {
    private openApprovals: ReadonlyMap<string, number> = new Map();
    private items: string[] = [];
    private listeners = new Set<string>();
    private cache: Map<string, string>;
    constructor() {
        this.cache = new Map();
    }
}
"#;
    let types = type_bindings(source, "tracker.ts");
    let ctors = constructor_bindings(source, "tracker.ts");

    let items_slot = format!("this.items{JS_BUILTIN_SLOT}");
    for (target, expected_type) in [
        ("this.openApprovals", "ReadonlyMap"),
        (items_slot.as_str(), "Array"),
        ("this.cache", "Map"),
    ] {
        assert!(
            types
                .iter()
                .any(|(t, ty)| t == target && ty == expected_type),
            "expected type binding ({target}, {expected_type}) in {types:?}"
        );
    }

    for (target, expected_ctor) in [("this.listeners", "Set"), ("this.cache", "Map")] {
        assert!(
            ctors
                .iter()
                .any(|(t, ty)| t == target && ty == expected_ctor),
            "expected constructor binding ({target}, {expected_ctor}) in {ctors:?}"
        );
    }
}

#[test]
fn js_and_ts_literal_initializers_bind_array_string_and_regexp() {
    let source = r#"
const HUNK_HEADER_RE = /^@@ -(\d+)/;

function parse(raw, prefix = "") {
    const entries = [];
    let current = "init";
    const templ = `hello ${raw}`;
    return { entries, current, templ, HUNK_HEADER_RE, prefix };
}
"#;
    let bindings = type_bindings(source, "parse.js");

    for (target, expected_type) in [
        ("HUNK_HEADER_RE", "RegExp"),
        ("entries", "Array"),
        ("current", "string"),
        ("templ", "string"),
        ("prefix", "string"),
    ] {
        let slot = format!("{target}{JS_LITERAL_SLOT}");
        assert!(
            bindings
                .iter()
                .any(|(t, ty)| t == &slot && ty == expected_type),
            "expected literal binding ({slot}, {expected_type}) in {bindings:?}"
        );
    }
}

#[test]
fn class_field_nested_constructor_in_array_does_not_bind_field() {
    let source = r#"
export class App {
    values = [new Map()];
    direct = (new Set());
}
"#;
    let ctors = constructor_bindings(source, "app.ts");
    assert!(
        !ctors
            .iter()
            .any(|(t, ty)| t == "this.values" && ty == "Map"),
        "inner new Map() inside array must not bind this.values: {ctors:?}"
    );
    assert!(
        ctors
            .iter()
            .any(|(t, ty)| t == "this.direct" && ty == "Set"),
        "parenthesized direct constructor should still bind this.direct: {ctors:?}"
    );
}

#[test]
fn anonymous_callback_bindings_do_not_leak_to_outer_function() {
    let source = r#"
export function outer(xs) {
    items.forEach(() => {
        const xs = [];
        xs.push(1);
    });
    return xs.run();
}
"#;
    let bindings = type_bindings(source, "cb.ts");
    assert!(
        !bindings.iter().any(|(t, _)| t.starts_with("xs")),
        "callback-local xs must not emit binding attributed to outer: {bindings:?}"
    );
}

#[test]
fn qualified_constructor_preserves_receiver_expr() {
    let ext = extract_file(
        "ns.ts",
        r#"
import * as custom from 'outside';
export function make() {
    const s = new custom.Set();
    return s;
}
"#,
    );
    let ctor = ext
        .references
        .iter()
        .find(|r| r.kind == ReferenceKind::Constructor && r.name == "Set")
        .expect("expected Constructor reference for Set");
    assert_eq!(ctor.receiver_expr.as_deref(), Some("custom"));
}
