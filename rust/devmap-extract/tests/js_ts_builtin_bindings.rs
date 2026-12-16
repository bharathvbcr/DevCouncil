use devmap_extract::extract_file;
use devmap_extract::model::ReferenceKind;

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

    for (target, expected_type) in [
        ("rows", "Array"),
        ("collapsed", "ReadonlySet"),
        ("lookup", "Map"),
        ("label", "string"),
        ("count", "number"),
        ("items", "Array"),
        ("seen", "Set"),
        ("table", "ReadonlyMap"),
        ("mapping", "Record"),
        ("weak", "WeakMap"),
        ("weakSet", "WeakSet"),
        ("arr", "Array"),
        ("roArr", "ReadonlyArray"),
        ("nullable", "Array"),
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
        !bindings.iter().any(|(t, _)| t == "ambiguous"),
        "multi-type union parameter must not bind: {bindings:?}"
    );
    assert!(
        !bindings.iter().any(|(t, _)| t == "union"),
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

    for (target, expected_type) in [
        ("this.openApprovals", "ReadonlyMap"),
        ("this.items", "Array"),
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
        assert!(
            bindings
                .iter()
                .any(|(t, ty)| t == target && ty == expected_type),
            "expected literal binding ({target}, {expected_type}) in {bindings:?}"
        );
    }
}
