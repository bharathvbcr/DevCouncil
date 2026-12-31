use devmap_extract::extract_file;
use devmap_extract::model::Extraction;
use devmap_resolve::model::{ResolutionResult, UnresolvedClass, UnresolvedKind};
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

fn call_classes_for(result: &ResolutionResult, name: &str) -> Vec<String> {
    result
        .unresolved
        .iter()
        .filter(|row| row.kind == UnresolvedKind::Call && row.callee_name == name)
        .map(|row| row.class.label().to_string())
        .collect()
}

#[test]
fn sql_builtins_classify_case_insensitively_while_non_builtins_stay_unclassified() {
    let schema = r#"
CREATE VIEW summary AS
SELECT
    COUNT(*) AS total_rows,
    coalesce(SUM(amount), 0) AS total_amount,
    JSON_EXTRACT(payload, '$.kind') AS kind,
    json_valid(payload) AS valid_json,
    STRFTIME('%s', 'now') AS ts,
    LOWER(name) AS lower_name,
    unknown_custom_fn(id) AS custom_val
FROM items;
"#;
    // Declare a namesake in another SQL file? No, keep unknown_custom_fn declared
    // in two files so it is ambiguous (Unresolved) rather than NoNamesake,
    // proving non-builtins are NOT classified as Builtin.
    let dup1 =
        "CREATE FUNCTION unknown_custom_fn(x INT) RETURNS INT AS $$ SELECT x; $$ LANGUAGE sql;";
    let dup2 =
        "CREATE FUNCTION unknown_custom_fn(x INT) RETURNS INT AS $$ SELECT x; $$ LANGUAGE sql;";
    let result = resolve(&[("schema.sql", schema), ("a.sql", dup1), ("b.sql", dup2)]);

    for builtin in [
        "COUNT",
        "coalesce",
        "SUM",
        "JSON_EXTRACT",
        "json_valid",
        "STRFTIME",
        "LOWER",
    ] {
        let classes = call_classes_for(&result, builtin);
        assert!(
            !classes.is_empty(),
            "expected SQL builtin `{builtin}` to be recorded in unresolved ledger"
        );
        assert!(
            classes.iter().all(|c| c == "builtin"),
            "SQL builtin `{builtin}` must classify as builtin, got {classes:?}"
        );
    }

    let custom = call_classes_for(&result, "unknown_custom_fn");
    assert!(
        !custom.is_empty() && custom.iter().all(|c| c != "builtin"),
        "non-builtin SQL function must not classify as builtin, got {custom:?}"
    );
}

#[test]
fn sql_resolves_call_statements_schema_qualified_and_case_insensitive_routines() {
    let funcs = r#"
CREATE FUNCTION add_one(n integer) RETURNS integer AS $$
  SELECT n + 1;
$$ LANGUAGE sql;

CREATE PROCEDURE refresh_all() LANGUAGE sql AS $$
  SELECT public.add_one(1);
  SELECT ADD_ONE(3);
$$;
"#;
    let jobs = r#"
CREATE PROCEDURE run_job() LANGUAGE sql AS $$
  CALL refresh_all();
  CALL public.refresh_all();
  SELECT public.add_one(4);
  SELECT ADD_ONE(5);
$$;
"#;
    let result = resolve(&[("funcs.sql", funcs), ("jobs.sql", jobs)]);

    let has_edge = |src_sym: &str, dst_sym: &str| {
        result.edges.iter().any(|edge| {
            edge.edge_kind == devmap_extract::model::EdgeKind::Calls
                && edge.source_symbol == src_sym
                && edge.target_symbol == dst_sym
        })
    };

    assert!(
        has_edge("funcs.sql::refresh_all", "funcs.sql::add_one"),
        "expected refresh_all -> add_one (same-file public.add_one and ADD_ONE), edges: {:?}, unresolved: {:?}",
        result.edges,
        result.unresolved
    );
    assert!(
        has_edge("jobs.sql::run_job", "funcs.sql::refresh_all"),
        "expected run_job -> refresh_all (cross-file CALL refresh_all and CALL public.refresh_all), edges: {:?}, unresolved: {:?}",
        result.edges,
        result.unresolved
    );
    assert!(
        has_edge("jobs.sql::run_job", "funcs.sql::add_one"),
        "expected run_job -> add_one (cross-file public.add_one and ADD_ONE), edges: {:?}, unresolved: {:?}",
        result.edges,
        result.unresolved
    );
    assert!(
        !result.unresolved.iter().any(|row| {
            row.kind == UnresolvedKind::Call
                && matches!(
                    row.callee_name.as_str(),
                    "add_one" | "ADD_ONE" | "refresh_all"
                )
        }),
        "all SQL routine calls should resolve without unresolved/uninferred_receiver entries: {:?}",
        result.unresolved
    );
}

#[test]
fn field_and_method_declarations_do_not_veto_host_global_objects() {
    // Member declarations (Field and Method) sharing host-global names must NOT
    // veto HOST_GLOBAL_OBJECTS globally.
    let types = r#"
export interface PageState {
    document: string;
    window: string;
    process: string;
    location: string;
    crypto: string;
    sessionStorage: string;
}

export class Worker {
    process() { return 1; }
    location() { return ""; }
    getElementById() {}
    open() {}
    exit() {}
    reload() {}
    randomUUID() {}
    getItem() {}
}
"#;
    let user = r#"
export function run() {
    document.getElementById("root");
    window.open("/");
    process.exit(0);
    location.reload();
    crypto.randomUUID();
    sessionStorage.getItem("k");
}
"#;
    let result = resolve(&[("types.ts", types), ("user.ts", user)]);

    for callee in [
        "getElementById",
        "open",
        "exit",
        "reload",
        "randomUUID",
        "getItem",
    ] {
        let classes = call_classes_for(&result, callee);
        assert!(
            !classes.is_empty() && classes.iter().all(|c| c == "host_global"),
            "host global call `{callee}` must not be vetoed by Field/Method declarations, got {classes:?}"
        );
    }
}

#[test]
fn pure_host_global_property_paths_classify_while_call_results_stay_guarded() {
    let namesakes = r#"
export class Helpers {
    startsWith() {}
    reload() {}
    padStart() {}
    run() {}
}
"#;
    let user = r#"
export function check(rows: unknown[]) {
    process.env.PWD.startsWith("/");
    window.location.reload();
    JSON.stringify(rows).padStart(4);
    window.customFactory().run();
}
"#;
    let result = resolve(&[("helpers.ts", namesakes), ("check.ts", user)]);

    assert_eq!(call_classes_for(&result, "startsWith"), vec!["host_global"]);
    assert_eq!(call_classes_for(&result, "reload"), vec!["host_global"]);
    assert_eq!(
        call_classes_for(&result, "padStart"),
        vec!["uninferred_receiver"],
        "JSON.stringify(rows).padStart must stay guarded as a CallResult"
    );
    assert_eq!(
        call_classes_for(&result, "run"),
        vec!["uninferred_receiver"],
        "window.customFactory().run must stay guarded as a CallResult"
    );
}

#[test]
fn regex_and_array_literals_classify_as_builtin_without_callee_heuristics() {
    let namesakes = r#"
export class Fake {
    test() {}
    map() {}
    filter() {}
}
"#;
    let user = r#"
export function run(items: string[], value: string) {
    /^[a-z]+$/i.test(value);
    [1, 2].map((x) => x);
    [...items].filter(Boolean);
}
"#;
    let result = resolve(&[("fake.ts", namesakes), ("run.ts", user)]);

    assert_eq!(call_classes_for(&result, "test"), vec!["builtin"]);
    assert_eq!(call_classes_for(&result, "map"), vec!["builtin"]);
    assert_eq!(call_classes_for(&result, "filter"), vec!["builtin"]);
}

#[test]
fn dom_bound_locals_and_chains_classify_in_svelte_and_html_and_respect_shadowing() {
    // Declare corpus namesakes for every DOM method we call so that without DOM
    // provenance they would land in `uninferred_receiver` instead of `no_namesake`.
    let namesakes = r#"
export class Dummy {
    click() {}
    getAttribute() {}
    add() {}
    setProperty() {}
    focus() {}
    forEach() {}
}
"#;
    let svelte = r#"<script lang="ts">
const btn = document.querySelector(".go");
export function onOpen() {
    btn.click();
    btn.getAttribute("id");
    btn.classList.add("open");
    btn.style.setProperty("--x", "1");
    const row = btn.closest(".row");
    row.focus();
    const items = document.querySelectorAll("li");
    items.forEach(() => {});
}
export function nonDom(makeObj: any) {
    const custom = makeObj();
    custom.click();
}
export function shadowedDoc(document: any) {
    const el = document.querySelector(".x");
    el.focus();
}
</script>
"#;
    let html = r#"<!doctype html>
<html>
<body>
<script>
const input = document.getElementById("q");
input.focus();
document.createElement("div").classList.add("ready");
</script>
</body>
</html>
"#;
    let result = resolve(&[
        ("dummy.ts", namesakes),
        ("Panel.svelte", svelte),
        ("index.html", html),
    ]);

    // Check Svelte DOM-bound calls -> Builtin
    let by_site = |file: &str, caller_contains: &str, callee: &str| -> Vec<&UnresolvedClass> {
        result
            .unresolved
            .iter()
            .filter(|row| {
                row.kind == UnresolvedKind::Call
                    && row.source_file == file
                    && row.source_symbol.contains(caller_contains)
                    && row.callee_name == callee
            })
            .map(|row| &row.class)
            .collect()
    };

    for callee in [
        "click",
        "getAttribute",
        "add",
        "setProperty",
        "focus",
        "forEach",
    ] {
        let classes = by_site("Panel.svelte", "onOpen", callee);
        assert!(
            !classes.is_empty() && classes.iter().all(|c| **c == UnresolvedClass::Builtin),
            "Svelte DOM call `onOpen -> {callee}` must classify as Builtin, got {classes:?}"
        );
    }

    // Non-DOM local object calling `.click()` MUST stay UninferredReceiver (no callee_name rules).
    assert_eq!(
        by_site("Panel.svelte", "nonDom", "click"),
        vec![&UnresolvedClass::UninferredReceiver]
    );

    // Locally shadowed `document` MUST disable DOM propagation.
    assert_eq!(
        by_site("Panel.svelte", "shadowedDoc", "focus"),
        vec![&UnresolvedClass::UninferredReceiver]
    );

    // HTML top-level `<script>` DOM calls -> Builtin
    let html_focus = by_site("index.html", "index.html", "focus");
    assert_eq!(html_focus, vec![&UnresolvedClass::Builtin]);
    let html_add = by_site("index.html", "index.html", "add");
    assert_eq!(html_add, vec![&UnresolvedClass::Builtin]);

    // Repository-declared `class Document` MUST veto DOM propagation across the family.
    let custom_doc = "export class Document { querySelector(s: string) { return s; } }";
    let vetoed_result = resolve(&[
        ("dummy.ts", namesakes),
        ("doc.ts", custom_doc),
        ("Panel.svelte", svelte),
    ]);
    let vetoed_click: Vec<&UnresolvedClass> = vetoed_result
        .unresolved
        .iter()
        .filter(|row| {
            row.kind == UnresolvedKind::Call
                && row.source_file == "Panel.svelte"
                && row.source_symbol.contains("onOpen")
                && row.callee_name == "click"
        })
        .map(|row| &row.class)
        .collect();
    assert_eq!(
        vetoed_click,
        vec![&UnresolvedClass::UninferredReceiver],
        "repo-declared `class Document` must veto DOM binding propagation"
    );
}
