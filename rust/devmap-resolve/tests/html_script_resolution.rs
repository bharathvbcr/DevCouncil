use devmap_extract::extract_file;
use devmap_extract::model::EdgeKind;
use devmap_resolve::model::{LangFamily, UnresolvedKind};
use devmap_resolve::Resolver;

#[test]
fn html_belongs_to_jsts_family_and_resolves_local_src_and_module_imports() {
    assert_eq!(LangFamily::from_lang("html"), LangFamily::JsTs);

    let extractions = vec![
        extract_file(
            "harness/terminal.html",
            r#"<!doctype html>
<html>
  <head>
    <script src="./hostOverrides.js"></script>
    <script src="../shared/util.mjs"></script>
    <script src="./legacy.cjs"></script>
    <script type="module" src="/harness/Primitives.ts"></script>
    <script src="/theme-boot.js"></script>
    <script src="https://cdn.example.com/analytics.js?v=2"></script>
    <script src="//cdn.example.com/widget.js"></script>
    <script src="/@vite/client"></script>
  </head>
  <body>
    <script type="module">
      import { createChecks } from "./checks.ts";
      import { renderView } from "./view.tsx";
      createChecks();
      renderView();
    </script>
  </body>
</html>
"#,
        ),
        extract_file(
            "harness/hostOverrides.js",
            "window.__hostOverride = true;\n",
        ),
        extract_file(
            "shared/util.mjs",
            "export function utilHelper() { return 1; }\n",
        ),
        extract_file("harness/legacy.cjs", "module.exports = {};\n"),
        extract_file(
            "harness/Primitives.ts",
            "export function mountPrimitives() { return 2; }\n",
        ),
        extract_file("public/theme-boot.js", "window.__theme = 'dark';\n"),
        extract_file(
            "harness/checks.ts",
            "export function createChecks() { return true; }\n",
        ),
        extract_file(
            "harness/view.tsx",
            "export function renderView() { return null; }\n",
        ),
    ];

    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let result = resolver
        .resolve_all(&extractions)
        .expect("resolution must succeed");

    let import_edges: Vec<(&str, &str)> = result
        .edges
        .iter()
        .filter(|e| e.edge_kind == EdgeKind::Imports && e.source_file == "harness/terminal.html")
        .map(|e| (e.source_file.as_str(), e.target_file.as_str()))
        .collect();

    for target in [
        "harness/hostOverrides.js",
        "shared/util.mjs",
        "harness/legacy.cjs",
        "harness/Primitives.ts",
        "public/theme-boot.js",
        "harness/checks.ts",
        "harness/view.tsx",
    ] {
        assert!(
            import_edges.contains(&("harness/terminal.html", target)),
            "expected Imports edge harness/terminal.html -> {target}; got {import_edges:?}"
        );
    }

    let call_targets: Vec<&str> = result
        .edges
        .iter()
        .filter(|e| e.edge_kind == EdgeKind::Calls && e.source_file == "harness/terminal.html")
        .map(|e| e.target_symbol.as_str())
        .collect();
    assert!(
        call_targets.contains(&"harness/checks.ts::createChecks"),
        "expected Calls edge to createChecks; got {call_targets:?}"
    );
    assert!(
        call_targets.contains(&"harness/view.tsx::renderView"),
        "expected Calls edge to renderView; got {call_targets:?}"
    );

    let unresolved_imports: Vec<&str> = result
        .unresolved
        .iter()
        .filter(|u| u.source_file == "harness/terminal.html" && u.kind == UnresolvedKind::Import)
        .map(|u| u.callee_name.as_str())
        .collect();
    assert!(
        unresolved_imports.is_empty(),
        "external CDN and virtual script srcs must produce no unresolved imports: {unresolved_imports:?}"
    );
}
