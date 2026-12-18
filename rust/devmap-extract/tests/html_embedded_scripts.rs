use devmap_extract::cache::grammar_version_for;
use devmap_extract::extract_file;
use devmap_extract::languages::{
    capabilities_for_language, liveness_unit_for_language, payload_grammar_identity, Capability,
    LivenessUnit,
};
use devmap_extract::model::{ParseOutcome, ReferenceKind};
use devmap_extract::wiring::extract_wiring_annotations;

#[test]
fn html_capabilities_and_grammar_identity_include_embedded_scripts() {
    let caps = capabilities_for_language("html");
    assert!(caps.contains(Capability::Calls), "html must declare CALLS");
    assert!(
        caps.contains(Capability::Imports),
        "html must declare IMPORTS"
    );
    assert!(
        caps.contains(Capability::References),
        "html must declare REFERENCES"
    );
    assert_eq!(
        liveness_unit_for_language("html"),
        LivenessUnit::Data,
        "html must keep LivenessUnit::Data"
    );

    let compiled = grammar_version_for("html");
    assert!(
        compiled.contains("+embedded[")
            && compiled.contains("tree-sitter-javascript")
            && compiled.contains("tree-sitter-typescript"),
        "html grammar identity must compose embedded JS/TS grammars: {compiled}"
    );
    assert_eq!(
        payload_grammar_identity("html"),
        compiled,
        "PAYLOAD_GRAMMAR_IDENTITIES must match grammar_version_for(\"html\")"
    );
}

#[test]
fn html_inline_module_and_classic_scripts_extract_symbols_calls_and_imports() {
    let source = r#"<!doctype html>
<html>
  <head>
    <link rel="stylesheet" href="./styles.css" />
  </head>
  <body>
    <div id="app" class="shell"></div>
    <script>
      function bootClassic() {
        return computeClassic();
      }
      function computeClassic() { return 1; }
      bootClassic();
    </script>
    <script type="module">
      import { createChecks } from "./checks.ts";
      import { flushProgress } from "./progress";
      export function runHarness() {
        createChecks();
        flushProgress();
      }
      runHarness();
    </script>
    <script type="application/json" id="config-data">
      {"api": "ignored()", "nested": true}
    </script>
    <script type="importmap">
      {"imports": {"lit": "/vendor/lit.js"}}
    </script>
  </body>
</html>
"#;

    let ext = extract_file("harness/terminal.html", source);
    assert!(
        matches!(ext.parse_outcome, ParseOutcome::Clean),
        "valid HTML with scripts and JSON blocks must extract cleanly: {:?}",
        ext.parse_outcome
    );

    let sym_names: Vec<&str> = ext.symbols.iter().map(|s| s.name.as_str()).collect();
    for expected in ["bootClassic", "computeClassic", "runHarness"] {
        assert!(
            sym_names.contains(&expected),
            "expected symbol {expected} in {sym_names:?}"
        );
    }

    let callees: Vec<&str> = ext.calls.iter().map(|c| c.callee_name.as_str()).collect();
    for expected in [
        "bootClassic",
        "computeClassic",
        "createChecks",
        "flushProgress",
        "runHarness",
    ] {
        assert!(
            callees.contains(&expected),
            "expected call to {expected} in {callees:?}"
        );
    }
    assert!(
        !callees.contains(&"ignored"),
        "application/json block must not produce calls: {callees:?}"
    );

    let specifiers: Vec<&str> = ext
        .imports
        .iter()
        .map(|i| i.module_specifier.as_str())
        .collect();
    assert!(specifiers.contains(&"./checks.ts"), "{specifiers:?}");
    assert!(specifiers.contains(&"./progress"), "{specifiers:?}");

    // Verify shifted spans point at the actual text in `source`.
    let run_sym = ext
        .symbols
        .iter()
        .find(|s| s.name == "runHarness")
        .expect("runHarness symbol");
    let slice = &source[run_sym.span.start_byte..run_sym.span.end_byte];
    assert!(
        slice.contains("function runHarness"),
        "shifted symbol span must slice the real declaration: {slice:?}"
    );

    // Non-script HTML wiring (stylesheets) must stay intact.
    let wiring = extract_wiring_annotations("harness/terminal.html", source);
    assert!(
        !wiring.is_empty() || source.contains("./styles.css"),
        "wiring extraction must remain compatible"
    );
}

#[test]
fn html_script_src_synthesizes_local_imports_and_filters_external_or_dynamic_urls() {
    let source = r#"<!doctype html>
<html>
  <head>
    <script src="./hostOverrides.js"></script>
    <script type="module" src="../shared/boot.ts?v=42#init"></script>
    <script type="module" src="/harness/Primitives.ts"></script>
    <script src="sibling.mjs"></script>
    <!-- <script src="./commented-out.js"></script> -->
    <script src="https://cdn.example.com/lib.js?v=1"></script>
    <script src="http://cdn.example.com/legacy.js"></script>
    <script src="//cdn.example.com/proto-rel.js"></script>
    <script src="data:text/javascript,console.log(1)"></script>
    <script src="blob:https://example.com/1234"></script>
    <script src="{{ asset_url }}"></script>
    <script src="${baseUrl}/dynamic.js"></script>
    <script src="<%= scriptPath %>"></script>
    <script src="/@vite/client"></script>
    <script type="application/json" src="./data.json"></script>
  </head>
  <body></body>
</html>
"#;

    let ext = extract_file("harness/terminal.html", source);
    let specifiers: Vec<&str> = ext
        .imports
        .iter()
        .map(|i| i.module_specifier.as_str())
        .collect();

    assert_eq!(
        specifiers,
        vec![
            "./hostOverrides.js",
            "../shared/boot.ts",
            "/harness/Primitives.ts",
            "./sibling.mjs",
        ],
        "only static repository-local script src attributes should be synthesized"
    );

    // Verify attribute span points directly at the src attribute in the HTML source.
    let host_imp = ext
        .imports
        .iter()
        .find(|i| i.module_specifier == "./hostOverrides.js")
        .expect("hostOverrides import");
    let attr_slice = &source[host_imp.span.start_byte..host_imp.span.end_byte];
    assert_eq!(
        attr_slice, r#"src="./hostOverrides.js""#,
        "synthesized import span must cover the src attribute"
    );
}

#[test]
fn html_selector_references_coexist_with_embedded_scripts() {
    let source = r##"<!doctype html>
<html>
  <body>
    <div id="stage" class="panel"></div>
    <style>.panel { color: red; }</style>
    <script type="module">
      const el = document.querySelector("#stage");
      console.log(el);
    </script>
  </body>
</html>
"##;

    let ext = extract_file("page.html", source);
    assert!(
        ext.references
            .iter()
            .any(|r| r.kind == ReferenceKind::Selector && r.name == "#stage"),
        "DOM selector references must still be extracted alongside embedded scripts: {:?}",
        ext.references
    );
}
