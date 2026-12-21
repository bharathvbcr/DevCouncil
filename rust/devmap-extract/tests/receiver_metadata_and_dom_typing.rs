use devmap_extract::extract_file;
use devmap_extract::model::{DomType, ExtractedCall, LocalBinding, ReceiverKind};

fn call_by_callee<'a>(calls: &'a [ExtractedCall], callee: &str) -> &'a ExtractedCall {
    calls
        .iter()
        .find(|c| c.callee_name == callee)
        .unwrap_or_else(|| {
            panic!(
                "expected call to `{callee}`, got {:?}",
                calls
                    .iter()
                    .map(|c| (&c.callee_name, &c.receiver_expr, c.receiver_kind))
                    .collect::<Vec<_>>()
            )
        })
}

#[test]
fn js_ts_receiver_kind_separates_literals_property_paths_and_call_results() {
    let source = r#"
export function run(items: string[], rows: unknown[]) {
    "abc".trim();
    `hi ${items.length}`.split(",");
    /^[a-z]+$/i.test("hello");
    [1, 2].map((x) => x + 1);
    [...items].filter(Boolean);
    process.env.PWD.startsWith("/");
    window.location.reload();
    JSON.stringify(rows).padStart(4);
    document.querySelector(".btn").click();
}
"#;
    let ext = extract_file("app.ts", source);

    assert_eq!(
        call_by_callee(&ext.calls, "trim").receiver_kind,
        Some(ReceiverKind::StringLiteral)
    );
    assert_eq!(
        call_by_callee(&ext.calls, "split").receiver_kind,
        Some(ReceiverKind::StringLiteral)
    );
    assert_eq!(
        call_by_callee(&ext.calls, "test").receiver_kind,
        Some(ReceiverKind::RegexLiteral)
    );
    assert_eq!(
        call_by_callee(&ext.calls, "map").receiver_kind,
        Some(ReceiverKind::ArrayLiteral)
    );
    assert_eq!(
        call_by_callee(&ext.calls, "filter").receiver_kind,
        Some(ReceiverKind::ArrayLiteral)
    );
    assert_eq!(
        call_by_callee(&ext.calls, "startsWith").receiver_kind,
        Some(ReceiverKind::PropertyPath)
    );
    assert_eq!(
        call_by_callee(&ext.calls, "reload").receiver_kind,
        Some(ReceiverKind::PropertyPath)
    );
    assert_eq!(
        call_by_callee(&ext.calls, "padStart").receiver_kind,
        Some(ReceiverKind::CallResult)
    );
    let click = call_by_callee(&ext.calls, "click");
    assert_eq!(click.receiver_kind, Some(ReceiverKind::CallResult));
    assert_eq!(click.receiver_dom_type, Some(DomType::Element));
}

#[test]
fn svelte_and_html_scripts_emit_receiver_kind_and_dom_binding_types() {
    let svelte = r#"<script lang="ts">
const btn = document.querySelector(".go");
function activate() {
    btn.click();
    btn.classList.add("active");
    const row = btn.closest(".row");
    row.getAttribute("data-id");
    const items = document.querySelectorAll("li");
    items.forEach(() => {});
}
</script>
<button class="go">Go</button>
"#;
    let svelte_ext = extract_file("Panel.svelte", svelte);
    let click = call_by_callee(&svelte_ext.calls, "click");
    assert_eq!(click.receiver_kind, Some(ReceiverKind::PropertyPath));
    assert_eq!(click.receiver_dom_type, Some(DomType::Element));
    assert_eq!(
        svelte_ext
            .local_binding_at(click.span.start_byte, "btn")
            .and_then(|b| b.dom_type),
        Some(DomType::Element)
    );

    let add = call_by_callee(&svelte_ext.calls, "add");
    assert_eq!(add.receiver_kind, Some(ReceiverKind::PropertyPath));
    assert_eq!(add.receiver_dom_type, Some(DomType::DOMTokenList));

    let get_attr = call_by_callee(&svelte_ext.calls, "getAttribute");
    assert_eq!(get_attr.receiver_dom_type, Some(DomType::Element));
    assert_eq!(
        svelte_ext
            .local_binding_at(get_attr.span.start_byte, "row")
            .and_then(|b| b.dom_type),
        Some(DomType::Element)
    );

    let for_each = call_by_callee(&svelte_ext.calls, "forEach");
    assert_eq!(for_each.receiver_dom_type, Some(DomType::NodeList));

    let html = r#"<!doctype html>
<html>
<body>
<script>
const input = document.getElementById("q");
input.focus();
input.style.setProperty("--gap", "4px");
const el = document.createElement("div");
const ds = el.dataset;
ds.hasOwnProperty("key");
</script>
</body>
</html>
"#;
    let html_ext = extract_file("index.html", html);
    let focus = call_by_callee(&html_ext.calls, "focus");
    assert_eq!(focus.receiver_kind, Some(ReceiverKind::PropertyPath));
    assert_eq!(focus.receiver_dom_type, Some(DomType::HTMLElement));
    assert_eq!(
        html_ext
            .local_binding_at(focus.span.start_byte, "input")
            .and_then(|b| b.dom_type),
        Some(DomType::HTMLElement)
    );

    let set_prop = call_by_callee(&html_ext.calls, "setProperty");
    assert_eq!(
        set_prop.receiver_dom_type,
        Some(DomType::CSSStyleDeclaration)
    );

    let has_own = call_by_callee(&html_ext.calls, "hasOwnProperty");
    assert_eq!(has_own.receiver_dom_type, Some(DomType::DOMStringMap));
}

#[test]
fn locally_shadowed_document_disables_dom_propagation() {
    let param_shadow = r#"
export function run(document: any) {
    const btn = document.querySelector(".go");
    btn.click();
}
"#;
    let ext = extract_file("param_shadow.ts", param_shadow);
    let click = call_by_callee(&ext.calls, "click");
    assert_eq!(click.receiver_dom_type, None);
    assert_eq!(
        ext.local_binding_at(click.span.start_byte, "btn")
            .and_then(|b| b.dom_type),
        None
    );

    let local_shadow = r#"
export function run(fake: any) {
    const document = fake;
    const btn = document.getElementById("go");
    btn.click();
}
"#;
    let ext2 = extract_file("local_shadow.ts", local_shadow);
    let click2 = call_by_callee(&ext2.calls, "click");
    assert_eq!(click2.receiver_dom_type, None);
    assert_eq!(
        ext2.local_binding_at(click2.span.start_byte, "btn")
            .and_then(|b| b.dom_type),
        None
    );

    let import_shadow = r#"
import { document } from "./mock-doc";
const btn = document.querySelector(".go");
btn.click();
"#;
    let ext3 = extract_file("import_shadow.ts", import_shadow);
    let click3 = call_by_callee(&ext3.calls, "click");
    assert_eq!(click3.receiver_dom_type, None);
}

#[test]
fn legacy_extraction_json_deserializes_without_receiver_metadata() {
    let call_json = r#"{
        "caller_symbol": "a.ts::run",
        "callee_name": "click",
        "receiver_expr": "btn",
        "span": { "start_byte": 10, "end_byte": 20 }
    }"#;
    let call: ExtractedCall = serde_json::from_str(call_json).expect("legacy ExtractedCall");
    assert_eq!(call.receiver_kind, None);
    assert_eq!(call.receiver_dom_type, None);

    let binding_json = r#"{
        "start_byte": 10,
        "name": "btn",
        "scope": "a.ts::run"
    }"#;
    let binding: LocalBinding = serde_json::from_str(binding_json).expect("legacy LocalBinding");
    assert_eq!(binding.dom_type, None);
}
