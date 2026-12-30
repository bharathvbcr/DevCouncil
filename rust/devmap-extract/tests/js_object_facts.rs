//! How a JS/TS module-scope object is built, as the extractor records it:
//! members in source order, spreads, `Object.assign` sources, aliases, and an
//! `Unknown` step wherever the source cannot be read.

use devmap_extract::extract_file;
use devmap_extract::model::{JsObjectFact, JsObjectPart};

fn facts(path: &str, source: &str) -> Vec<JsObjectFact> {
    extract_file(path, source).js_objects
}

fn declared<'a>(all: &'a [JsObjectFact], name: &str) -> &'a JsObjectFact {
    all.iter()
        .find(|fact| fact.declaration && fact.name == name)
        .unwrap_or_else(|| panic!("no declaration of {name} in {all:?}"))
}

fn spread(name: &str) -> JsObjectPart {
    JsObjectPart::Spread(name.to_string())
}

#[test]
fn a_literal_records_its_steps_in_source_order() {
    let all = facts(
        "a.ts",
        "export const w = { ...core, info() {}, run: () => 1, clear: clearLogs, shorthand, n: make(), ...late };\n",
    );
    assert_eq!(
        declared(&all, "w").parts,
        vec![
            spread("core"),
            JsObjectPart::Inline("info".into()),
            JsObjectPart::Inline("run".into()),
            JsObjectPart::Forward {
                key: "clear".into(),
                value: "clearLogs".into()
            },
            JsObjectPart::Forward {
                key: "shorthand".into(),
                value: "shorthand".into()
            },
            JsObjectPart::Opaque("n".into()),
            spread("late"),
        ]
    );
    assert_eq!(declared(&all, "w").alias_of, None);
}

#[test]
fn an_alias_and_an_object_assign_record_their_source() {
    let all = facts(
        "a.ts",
        "const core = {};\nconst a = core;\nconst b = ns.core;\nconst c = Object.assign({}, core, { x() {} });\nconst d = Object.assign(core, other);\n",
    );
    assert_eq!(declared(&all, "a").parts, vec![spread("core")]);
    assert_eq!(declared(&all, "a").alias_of.as_deref(), Some("core"));
    assert_eq!(declared(&all, "b").parts, vec![spread("ns.core")]);
    assert_eq!(
        declared(&all, "c").parts,
        vec![spread("core"), JsObjectPart::Opaque("x".into())],
        "a function inside a nested literal is no symbol of the const"
    );
    assert_eq!(declared(&all, "c").alias_of, None);
    assert_eq!(
        declared(&all, "d").parts,
        vec![spread("core"), spread("other")]
    );
    assert_eq!(declared(&all, "d").alias_of.as_deref(), Some("core"));
    // `Object.assign(core, other)` also writes into `core`.
    assert!(all
        .iter()
        .any(|f| !f.declaration && f.name == "core" && f.parts == vec![spread("other")]));
}

#[test]
fn what_cannot_be_read_is_unknown_not_skipped() {
    let all = facts(
        "a.ts",
        "const w = { ...make(), [k]: 1, ...(a ? b : c) };\nconst v = Object.assign({}, ...list);\n",
    );
    assert_eq!(
        declared(&all, "w").parts,
        vec![
            JsObjectPart::Unknown,
            JsObjectPart::Unknown,
            JsObjectPart::Unknown
        ]
    );
    assert_eq!(declared(&all, "v").parts, vec![JsObjectPart::Unknown]);
}

#[test]
fn a_mutation_in_a_callable_is_marked() {
    let all = facts(
        "a.ts",
        "const w = {};\nObject.assign(w, core);\nfunction patch() { Object.assign(w, other); }\n",
    );
    let mutations: Vec<_> = all.iter().filter(|f| !f.declaration).collect();
    assert_eq!(mutations.len(), 2);
    assert!(!mutations[0].in_callable && mutations[1].in_callable);
}

#[test]
fn only_a_module_scope_const_is_recorded() {
    let all = facts(
        "a.ts",
        "let a = { ...core };\nvar b = core;\nfunction f() { const c = { ...core }; use(c); }\nconst { d } = core;\n",
    );
    assert!(all.is_empty(), "got {all:?}");
    assert!(facts("a.py", "w = {**core}\n").is_empty());

    // A factory that returns its local const object records the factory's
    // return shape under `"f()"` and never leaks the local name `"c"`.
    let returned = facts(
        "a.ts",
        "function f() { const c = { ...core }; return c; }\n",
    );
    assert_eq!(returned.len(), 1, "got {returned:?}");
    assert_eq!(returned[0].name, "f()");
    assert_eq!(returned[0].parts, vec![JsObjectPart::Spread("core".into())]);
}

fn writes<'a>(all: &'a [JsObjectFact], name: &str) -> Vec<&'a JsObjectFact> {
    all.iter()
        .filter(|f| !f.declaration && f.name == name)
        .collect()
}

#[test]
fn member_writes_are_recorded_as_steps_with_their_context() {
    let all = facts(
        "a.ts",
        "const w: any = {};\nw.a = f;\nw['b'] = 1;\nw[k] = 1;\ndelete w.c;\nObject.defineProperty(w, 'd', {});\nReflect.set(w, 'e', 1);\nif (x) w.g = h;\nfunction p() { w.i = 1; }\n",
    );
    let w = writes(&all, "w");
    let parts: Vec<_> = w.iter().map(|f| f.parts.clone()).collect();
    assert_eq!(
        parts,
        vec![
            vec![JsObjectPart::Forward {
                key: "a".into(),
                value: "f".into()
            }],
            vec![JsObjectPart::Opaque("b".into())],
            vec![JsObjectPart::Unknown],
            vec![JsObjectPart::Opaque("c".into())],
            vec![JsObjectPart::Opaque("d".into())],
            vec![JsObjectPart::Opaque("e".into())],
            vec![JsObjectPart::Forward {
                key: "g".into(),
                value: "h".into()
            }],
            vec![JsObjectPart::Opaque("i".into())],
        ]
    );
    assert!(w[6].conditional && !w[6].in_callable);
    assert!(w[7].in_callable);
    assert!(!w[0].conditional && !w[0].in_callable);
}

#[test]
fn an_escape_is_an_unreadable_write_and_a_read_is_nothing() {
    let all = facts(
        "a.ts",
        "const w = {};\nconst a = w;\nfoo(w);\nconst o = { k: w };\nfunction r() { return w; }\nw.x();\nconst n = Object.keys(w);\nexport { w };\n",
    );
    // `const a = w` is an alias, `w.x()` and `Object.keys(w)` read.
    let unknowns: Vec<_> = writes(&all, "w")
        .into_iter()
        .filter(|f| f.parts == vec![JsObjectPart::Unknown])
        .collect();
    assert_eq!(unknowns.len(), 3, "foo(w), {{ k: w }}, return w: {all:?}");
    assert_eq!(declared(&all, "a").alias_of.as_deref(), Some("w"));
}

#[test]
fn a_getter_is_opaque_and_a_type_assertion_is_unwrapped() {
    let all = facts(
        "a.ts",
        "const w = { ...core, get info() { return f; }, run() {} };\nconst v = <Logger>{ ...core };\n",
    );
    assert_eq!(
        declared(&all, "w").parts,
        vec![
            spread("core"),
            JsObjectPart::Opaque("info".into()),
            JsObjectPart::Inline("run".into())
        ]
    );
    assert_eq!(declared(&all, "v").parts, vec![spread("core")]);
}

#[test]
fn an_embedded_script_carries_its_facts_at_file_offsets() {
    let source =
        "<template><div/></template>\n<script lang=\"ts\">\nconst w = { ...core };\n</script>\n";
    let all = facts("a.vue", source);
    let fact = declared(&all, "w");
    assert!(
        source[fact.start_byte..].starts_with("w ="),
        "the fact's offset is in the .vue file's own coordinates: {fact:?}"
    );
}

#[test]
fn factory_return_shapes_and_local_factory_spreads_are_recorded_soundly() {
    let source = "\
import { createTabActions } from './tabActions';
import { createViewNavigation } from './viewNavigation';

export function createStore() {
  const tabActions = createTabActions();
  const viewNav = createViewNavigation();
  function refresh() {}
  const store = {
    trustRepo: (p: string) => p,
    ...tabActions,
    refresh,
    ...viewNav,
  };
  return store;
}

export const mkConcise = () => ({ ping: () => 1 });

export function multiReturn(flag: boolean) {
  if (flag) return { a() {} };
  return { b() {} };
}

export function taintedSpread() {
  const actions = createTabActions();
  patch(actions);
  return { ...actions, own() {} };
}
";
    let all = facts("store.ts", source);
    assert_eq!(
        declared(&all, "createStore()").parts,
        vec![
            JsObjectPart::Inline("trustRepo".into()),
            spread("createTabActions()"),
            JsObjectPart::Forward {
                key: "refresh".into(),
                value: "refresh".into(),
            },
            spread("createViewNavigation()"),
        ]
    );
    assert_eq!(
        declared(&all, "mkConcise()").parts,
        vec![JsObjectPart::Inline("ping".into())]
    );
    assert!(
        !all.iter().any(|f| f.name == "multiReturn()"),
        "multi-return factory must abstain: {all:?}"
    );
    assert_eq!(
        declared(&all, "taintedSpread()").parts,
        vec![spread("actions"), JsObjectPart::Inline("own".into())],
        "escaped local factory binding must not be rewritten to a factory spread"
    );
}

#[test]
fn const_object_literal_and_stylesheet_create_emit_field_symbols_and_facts() {
    use devmap_extract::model::SymbolKind;

    let ts_ext = extract_file(
        "src/theme/tokens.ts",
        "export const colors = { text: '#fff', md: 12 } as const;\n",
    );
    let ts_fields: Vec<&str> = ts_ext
        .symbols
        .iter()
        .filter(|s| s.kind == SymbolKind::Field)
        .map(|s| s.qualified_name.as_str())
        .collect();
    assert!(
        ts_fields.contains(&"src/theme/tokens.ts::colors.text"),
        "expected colors.text field symbol, got {ts_fields:?}"
    );
    assert!(
        ts_fields.contains(&"src/theme/tokens.ts::colors.md"),
        "expected colors.md field symbol, got {ts_fields:?}"
    );
    assert!(
        ts_ext
            .symbols
            .iter()
            .find(|s| s.qualified_name == "src/theme/tokens.ts::colors.text")
            .is_some_and(|s| s.is_exported),
        "exported const object fields should be marked exported"
    );

    let js_ext = extract_file(
        "src/spacing.js",
        "export const spacing = { sm: 8, nested: { inner: 1 } };\n",
    );
    let js_fields: Vec<&str> = js_ext
        .symbols
        .iter()
        .filter(|s| s.kind == SymbolKind::Field)
        .map(|s| s.qualified_name.as_str())
        .collect();
    assert!(
        js_fields.contains(&"src/spacing.js::spacing.sm"),
        "expected spacing.sm field symbol in JS, got {js_fields:?}"
    );
    assert!(
        js_fields.contains(&"src/spacing.js::spacing.nested"),
        "expected spacing.nested field symbol in JS, got {js_fields:?}"
    );
    assert!(
        !js_fields.iter().any(|f| f.ends_with(".inner")),
        "nested object literal keys beyond top level must not emit fields: {js_fields:?}"
    );

    let tsx_ext = extract_file(
        "src/Screen.tsx",
        "\
import { StyleSheet, View } from 'react-native';
export function Screen() { return <View style={styles.card} />; }
const styles = StyleSheet.create({
  card: { flex: 1, padding: 12 },
  row: { flexDirection: 'row' },
});
",
    );
    let tsx_fields: Vec<&str> = tsx_ext
        .symbols
        .iter()
        .filter(|s| s.kind == SymbolKind::Field)
        .map(|s| s.qualified_name.as_str())
        .collect();
    assert!(
        tsx_fields.contains(&"src/Screen.tsx::styles.card"),
        "expected styles.card field symbol, got {tsx_fields:?}"
    );
    assert!(
        tsx_fields.contains(&"src/Screen.tsx::styles.row"),
        "expected styles.row field symbol, got {tsx_fields:?}"
    );
    assert!(
        !tsx_fields
            .iter()
            .any(|f| f.ends_with(".flex") || f.ends_with(".padding")),
        "nested StyleSheet properties must not emit field symbols: {tsx_fields:?}"
    );
    let styles_fact = declared(&tsx_ext.js_objects, "styles");
    assert_eq!(styles_fact.alias_of, None);
    assert_eq!(styles_fact.parts.len(), 2, "got {:?}", styles_fact.parts);
}

#[test]
fn non_const_local_and_computed_object_keys_do_not_emit_field_symbols() {
    use devmap_extract::model::SymbolKind;

    let ext = extract_file(
        "src/dynamic.ts",
        "\
let mutable = { a: 1 };
var legacy = { b: 2 };
function helper() {
  const local = { c: 3 };
  return local;
}
const k = 'd';
const mixed = { [k]: 4, fn: () => 5, ok: 'yes' };
",
    );
    let fields: Vec<&str> = ext
        .symbols
        .iter()
        .filter(|s| s.kind == SymbolKind::Field)
        .map(|s| s.qualified_name.as_str())
        .collect();
    assert_eq!(
        fields,
        vec!["src/dynamic.ts::mixed.ok"],
        "only static non-function keys on module-level const objects should emit fields: {fields:?}"
    );
}

/// Keys take only the room the file's declarations leave under the symbol
/// ceiling: a table of any size costs its own tail and never the file.
#[test]
fn a_huge_const_table_keeps_the_rest_of_its_file() {
    use devmap_extract::model::{ParseOutcome, SymbolKind};
    use devmap_extract::treesitter::MAX_FILE_SYMBOLS;

    let mut table = String::from("const TABLE = {\n");
    for index in 0..20_050 {
        table.push_str(&format!("  k{index}: {index},\n"));
    }
    table.push_str("};\n");
    let mut functions = String::new();
    for index in 0..50 {
        functions.push_str(&format!("function f{index}() {{ return g{index}(); }}\n"));
    }
    for source in [format!("{table}{functions}"), format!("{functions}{table}")] {
        let ext = extract_file("src/table.ts", &source);
        let count = |kind: SymbolKind| ext.symbols.iter().filter(|s| s.kind == kind).count();
        assert_eq!(count(SymbolKind::Function), 50, "{:?}", ext.parse_outcome);
        assert_eq!(ext.calls.len(), 50);
        // The file's own node is not a declaration; 50 functions and TABLE are.
        assert_eq!(count(SymbolKind::Field), MAX_FILE_SYMBOLS - 51);
        let ParseOutcome::Partial { error_ranges, .. } = &ext.parse_outcome else {
            panic!("the cut is not recorded: {:?}", ext.parse_outcome);
        };
        let cut = source.find("  k19949: ").unwrap() + 2;
        let end = source.find("k20049: 20049").unwrap() + "k20049: 20049".len();
        assert_eq!(
            error_ranges
                .iter()
                .map(|range| (range.start_byte, range.end_byte))
                .collect::<Vec<_>>(),
            [(cut, end)],
            "only the dropped keys are unread"
        );
        assert!(
            ext.diagnostics
                .iter()
                .any(|line| line.contains("101 key(s)")),
            "{:?}",
            ext.diagnostics
        );
    }
}

#[test]
fn a_repeated_key_is_one_symbol_in_every_language() {
    for path in ["src/a.js", "src/a.jsx", "src/a.ts", "src/a.tsx"] {
        let ext = extract_file(path, "const o = { a() {}, a: 1 };\n");
        let named: Vec<_> = ext
            .symbols
            .iter()
            .filter(|s| s.qualified_name == format!("{path}::o.a"))
            .map(|s| s.kind)
            .collect();
        assert_eq!(named.len(), 1, "{path}: {named:?}");
    }
}
