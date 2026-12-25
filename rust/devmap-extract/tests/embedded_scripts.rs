//! The code inside a template language's `<script>` blocks.
//!
//! Before `devmap-extract::embedded`, a `.svelte`, `.vue`, `.astro` or
//! `.liquid` file was parsed by its outer grammar only. Every one of those
//! grammars models the template and hands the script body back as one opaque
//! leaf, so the measured recovery on the fixtures below was, for all four
//! languages: **1 symbol** (the `File` node), **0 imports**, **0 calls**, and
//! **1 export** (the file itself, synthesised from the `File` node) — reported
//! as `ParseOutcome::Clean`, a complete-looking answer over a file whose entire
//! code half had never been read.
//!
//! Every test here fails against that code.

use devmap_extract::model::{ParseOutcome, ReferenceKind, SymbolKind};
use devmap_extract::{extract_file, Extraction};

const SVELTE: &str = r#"<script lang="ts">
  import { onMount } from 'svelte';
  import { formatLabel } from '../lib/format';

  export const widgetId: string = 'summary';

  function computeTotal(items: number[]): number {
    return items.reduce((sum, n) => sum + n, 0);
  }

  export function renderSummary(items: number[]): string {
    return formatLabel(computeTotal(items));
  }

  onMount(() => {
    renderSummary([1, 2, 3]);
  });
</script>

<h1>{widgetId}</h1>

<style>
  h1 { color: red; }
</style>
"#;

const VUE: &str = r#"<template>
  <div class="summary">{{ label }}</div>
</template>

<script lang="ts">
import { defineComponent } from 'vue';
import { formatLabel } from '../lib/format';

export function computeTotal(items: number[]): number {
  return items.reduce((sum, n) => sum + n, 0);
}

function renderSummary(items: number[]): string {
  return formatLabel(computeTotal(items));
}

export default defineComponent({
  name: 'Summary',
});
</script>

<style scoped>
.summary { color: red; }
</style>
"#;

const ASTRO: &str = r#"---
import Layout from '../layouts/Layout.astro';
import { formatLabel } from '../lib/format';

export function computeTotal(items: number[]): number {
  return items.reduce((sum, n) => sum + n, 0);
}

function renderSummary(items: number[]): string {
  return formatLabel(computeTotal(items));
}

const summary = renderSummary([1, 2, 3]);
---
<Layout>
  <p>{summary}</p>
</Layout>
"#;

const LIQUID: &str = r#"<div class="cart">
  {{ cart.item_count }}
</div>
<script type="module">
  import { formatLabel } from "/assets/format.js";

  function computeTotal(items) {
    return items.reduce((sum, n) => sum + n, 0);
  }

  function renderSummary(items) {
    return formatLabel(computeTotal(items));
  }

  renderSummary([1, 2, 3]);
</script>
"#;

fn declared_names(extraction: &Extraction) -> Vec<&str> {
    extraction
        .symbols
        .iter()
        .filter(|symbol| symbol.kind != SymbolKind::File)
        .map(|symbol| symbol.name.as_str())
        .collect()
}

fn callees(extraction: &Extraction) -> Vec<&str> {
    extraction
        .calls
        .iter()
        .map(|call| call.callee_name.as_str())
        .collect()
}

fn modules(extraction: &Extraction) -> Vec<&str> {
    extraction
        .imports
        .iter()
        .map(|import| import.module_specifier.as_str())
        .collect()
}

fn exported(extraction: &Extraction) -> Vec<&str> {
    extraction
        .exports
        .iter()
        .map(|export| export.exported_name.as_str())
        .collect()
}

/// Exactly one `File` node per file, whatever the merge does.
fn assert_single_file_node(extraction: &Extraction) {
    let files: Vec<&str> = extraction
        .symbols
        .iter()
        .filter(|symbol| symbol.kind == SymbolKind::File)
        .map(|symbol| symbol.qualified_name.as_str())
        .collect();
    assert_eq!(
        files,
        vec![extraction.file_path.as_str()],
        "a file has exactly one File node, spanning the whole file"
    );
}

/// Every span an extraction publishes must index the file on disk.
///
/// This is the failure mode that would make embedded extraction worse than the
/// blackout it replaces: a symbol whose span is region-relative renders as
/// whatever bytes happen to sit at that offset in the real file, and reads like
/// a right answer.
fn assert_every_span_is_inside(extraction: &Extraction, source: &str) {
    for symbol in &extraction.symbols {
        assert!(
            source
                .get(symbol.span.start_byte..symbol.span.end_byte)
                .is_some(),
            "symbol {:?} span {}..{} is not a character range of the {} byte source",
            symbol.name,
            symbol.span.start_byte,
            symbol.span.end_byte,
            source.len()
        );
    }
    for call in &extraction.calls {
        assert!(
            source
                .get(call.span.start_byte..call.span.end_byte)
                .is_some(),
            "call {:?} span {}..{} is not a character range of the source",
            call.callee_name,
            call.span.start_byte,
            call.span.end_byte
        );
    }
    for import in &extraction.imports {
        assert!(
            source
                .get(import.span.start_byte..import.span.end_byte)
                .is_some(),
            "import {:?} span is not a character range of the source",
            import.module_specifier
        );
    }
    for reference in &extraction.references {
        assert!(
            source
                .get(reference.span.start_byte..reference.span.end_byte)
                .is_some(),
            "reference {:?} span is not a character range of the source",
            reference.name
        );
    }
}

#[test]
fn a_svelte_script_block_declares_symbols_imports_calls_and_exports() {
    let extraction = extract_file("src/Summary.svelte", SVELTE);

    assert_single_file_node(&extraction);
    assert_eq!(extraction.language, "svelte");
    let names = declared_names(&extraction);
    assert!(
        names.contains(&"computeTotal") && names.contains(&"renderSummary"),
        "both functions declared in the <script> block must be symbols, got {names:?}"
    );
    let modules = modules(&extraction);
    assert!(
        modules.contains(&"svelte") && modules.contains(&"../lib/format"),
        "both imports in the <script> block must be recorded, got {modules:?}"
    );
    let callees = callees(&extraction);
    assert!(
        callees.contains(&"computeTotal"),
        "the call from renderSummary to computeTotal must be recorded, got {callees:?}"
    );
    assert!(
        callees.contains(&"formatLabel"),
        "the call to the imported formatLabel must be recorded, got {callees:?}"
    );
    assert!(
        exported(&extraction).contains(&"renderSummary"),
        "`export function renderSummary` must be an export, got {:?}",
        exported(&extraction)
    );

    // The names a script block declares are minted in the outer file's
    // namespace, so a call joins the symbol it names without a second rule.
    let render = extraction
        .symbols
        .iter()
        .find(|symbol| symbol.name == "renderSummary")
        .expect("renderSummary is declared");
    assert_eq!(render.qualified_name, "src/Summary.svelte::renderSummary");
    assert_eq!(
        render.parent_symbol.as_deref(),
        Some("src/Summary.svelte"),
        "a top-level declaration's parent is the real file, never a parse buffer"
    );
    let call = extraction
        .calls
        .iter()
        .find(|call| call.callee_name == "computeTotal")
        .expect("the inner call is recorded");
    assert_eq!(
        call.caller_symbol.as_deref(),
        Some("src/Summary.svelte::renderSummary"),
        "the caller is named with the outer file's path, so the edge joins a node that exists"
    );

    assert_every_span_is_inside(&extraction, SVELTE);
}

#[test]
fn a_svelte_template_identifier_is_a_reference_not_a_call() {
    const SOURCE: &str = r#"<script lang="ts">
  function publishRelease() {}
</script>
<button onclick={publishRelease}>Publish</button>
"#;
    let extraction = extract_file("src/Ops.svelte", SOURCE);
    assert!(
        !callees(&extraction).contains(&"publishRelease"),
        "onclick={{publishRelease}} hands the function over, nothing calls it: {:?}",
        callees(&extraction)
    );
    assert!(
        extraction
            .references
            .iter()
            .any(|r| r.name == "publishRelease"
                && r.kind == ReferenceKind::Name
                && r.receiver_expr.is_none()),
        "the handler must stay a use, or it is a dead-symbol cluster: {:?}",
        extraction.references
    );
    assert_every_span_is_inside(&extraction, SOURCE);
}

#[test]
fn a_svelte_arrow_handler_is_a_call() {
    const SOURCE: &str = r#"<script lang="ts">
  async function copyText(value: string) {}
  function openBranchMenu(e: MouseEvent) {}
</script>
<button onclick={() => void copyText(name)}>Copy</button>
<button oncontextmenu={(e) => openBranchMenu(e)}>Menu</button>
"#;
    let extraction = extract_file("src/Ops.svelte", SOURCE);
    let callees = callees(&extraction);
    assert!(
        callees.contains(&"copyText"),
        "onclick={{() => copyText(name)}} must record copyText, or the handler stays dead: {callees:?}"
    );
    assert!(
        callees.contains(&"openBranchMenu"),
        "an arrow wrapper around openBranchMenu must still be a call: {callees:?}"
    );
    assert_every_span_is_inside(&extraction, SOURCE);
}

#[test]
fn a_svelte_dynamic_import_is_an_import() {
    const SOURCE: &str = r#"<script lang="ts">
  const load = () => import("./CloneModal.svelte");
</script>
"#;
    let extraction = extract_file("src/App.svelte", SOURCE);
    assert!(
        modules(&extraction).contains(&"./CloneModal.svelte"),
        "import() must be an Import, not a call to a function named import: {:?}",
        modules(&extraction)
    );
    assert_every_span_is_inside(&extraction, SOURCE);
}

#[cfg(devmap_has_vendored_grammars)]
#[test]
fn a_vue_script_block_declares_symbols_imports_and_calls() {
    let extraction = extract_file("src/Summary.vue", VUE);

    assert_single_file_node(&extraction);
    let names = declared_names(&extraction);
    assert!(
        names.contains(&"computeTotal") && names.contains(&"renderSummary"),
        "got {names:?}"
    );
    let modules = modules(&extraction);
    assert!(
        modules.contains(&"vue") && modules.contains(&"../lib/format"),
        "got {modules:?}"
    );
    assert!(
        callees(&extraction).contains(&"computeTotal"),
        "got {:?}",
        callees(&extraction)
    );
    assert!(
        exported(&extraction).contains(&"computeTotal"),
        "got {:?}",
        exported(&extraction)
    );
    assert_every_span_is_inside(&extraction, VUE);
}

#[test]
fn an_astro_frontmatter_fence_declares_symbols_imports_and_calls() {
    let extraction = extract_file("src/pages/index.astro", ASTRO);

    assert_single_file_node(&extraction);
    let names = declared_names(&extraction);
    assert!(
        names.contains(&"computeTotal") && names.contains(&"renderSummary"),
        "got {names:?}"
    );
    let modules = modules(&extraction);
    assert!(
        modules.contains(&"../layouts/Layout.astro") && modules.contains(&"../lib/format"),
        "got {modules:?}"
    );
    let callees = callees(&extraction);
    assert!(
        callees.contains(&"computeTotal") && callees.contains(&"renderSummary"),
        "got {callees:?}"
    );
    assert_every_span_is_inside(&extraction, ASTRO);
}

/// A Liquid `<script>` is not in the Liquid parse tree at all.
///
/// The grammar models Liquid tags; the surrounding markup arrives as one opaque
/// `template_content` leaf. Recovering this block is a text scan over that
/// leaf's own byte range, so it is the case most likely to get offsets wrong.
#[test]
fn a_liquid_script_element_declares_symbols_imports_and_calls() {
    let extraction = extract_file("sections/cart.liquid", LIQUID);

    assert_single_file_node(&extraction);
    let names = declared_names(&extraction);
    assert!(
        names.contains(&"computeTotal") && names.contains(&"renderSummary"),
        "got {names:?}"
    );
    assert_eq!(
        modules(&extraction),
        vec!["/assets/format.js"],
        "the module import inside the <script> block must be recorded"
    );
    let callees = callees(&extraction);
    assert!(
        callees.contains(&"computeTotal") && callees.contains(&"renderSummary"),
        "got {callees:?}"
    );

    // The Liquid grammar's own output must survive the merge: `{{ cart.item_count }}`
    // sits before the script block and is the outer extraction's contribution.
    assert!(
        extraction
            .references
            .iter()
            .any(|reference| reference.name == "cart"),
        "the outer grammar's own references must not be lost when regions merge"
    );
    assert_every_span_is_inside(&extraction, LIQUID);
}

/// The failure mode that would make this worse than the blackout.
///
/// A span is a byte range into the file on disk. Every consumer that renders a
/// symbol slices the file with it, and `Span::line_range` counts newlines in
/// the same bytes — so a region-relative offset does not produce a coarser
/// answer, it produces a wrong one that reads like a right one. Multi-byte text
/// before the block is what separates a byte shift from a character shift.
#[test]
fn embedded_spans_index_the_outer_file_after_multibyte_text() {
    let source = "<h1>\u{1F600}\u{1F600} caf\u{e9} na\u{ef}ve \u{4e2d}\u{6587}</h1>\n\
                  <script lang=\"ts\">\n\
                  \x20 export function afterUtf8(): number { return 41 + 1; }\n\
                  </script>\n";
    let extraction = extract_file("src/Wide.svelte", source);

    let symbol = extraction
        .symbols
        .iter()
        .find(|symbol| symbol.name == "afterUtf8")
        .unwrap_or_else(|| {
            panic!(
                "the declaration after multi-byte text must be recovered, got {:?}",
                declared_names(&extraction)
            )
        });
    assert_eq!(
        source.get(symbol.span.start_byte..symbol.span.end_byte),
        Some("function afterUtf8(): number { return 41 + 1; }"),
        "the span must slice the declaration out of the outer file exactly"
    );
    assert_eq!(
        symbol.span.line_range(source),
        (3, 3),
        "the declaration is on line 3 of the outer file"
    );
    assert_every_span_is_inside(&extraction, source);
}

/// R6 — failure is never emptiness.
///
/// A `<script>` whose contents do not parse must not leave the file reporting
/// `Clean`. Before this module the file reported `Clean` no matter what the
/// script contained, because nothing ever looked at it.
#[test]
fn a_script_block_that_does_not_parse_makes_the_file_partial() {
    let source =
        "<script lang=\"ts\">\n  function ok() {}\n  function broken( { { {\n</script>\n<p>x</p>\n";
    let extraction = extract_file("Broken.svelte", source);

    match &extraction.parse_outcome {
        ParseOutcome::Partial { error_ranges, .. } => {
            assert!(
                !error_ranges.is_empty(),
                "a Partial outcome must name the bytes that were not understood"
            );
            for range in error_ranges {
                assert!(
                    source.get(range.start_byte..range.end_byte).is_some(),
                    "an error range must index the outer file: {}..{} of {} bytes",
                    range.start_byte,
                    range.end_byte,
                    source.len()
                );
                assert!(
                    range.start_byte >= 18,
                    "the error range must be relocated into the outer file, not left at the \
                     region's own offset ({}..{})",
                    range.start_byte,
                    range.end_byte
                );
            }
        }
        other => panic!("a script block that does not parse must not report Clean, got {other:?}"),
    }
    assert!(
        declared_names(&extraction).contains(&"ok"),
        "what did parse is still recovered"
    );
}

/// A template expression is not a `<script>` element. The outer grammar accepts
/// the attribute as text, so a file whose only fault is `() => broken(` used to
/// stay `Clean`: the inner failure was dropped and never reached
/// `fold_unparsed_ranges`.
#[test]
fn a_broken_template_expression_does_not_leave_the_file_clean() {
    let cases = [
        (
            "Broken.svelte",
            "<button onclick={() => broken(}>Go</button>\n",
        ),
        (
            "Broken.vue",
            "<template>\n<button onclick={() => broken(}>Go</button>\n</template>\n",
        ),
    ];
    for (path, source) in cases {
        let extraction = extract_file(path, source);
        let ParseOutcome::Partial { error_ranges, .. } = &extraction.parse_outcome else {
            panic!(
                "{path} must not stay Clean, got {:?}",
                extraction.parse_outcome
            );
        };
        let marker = source
            .find("() => broken(")
            .expect("the fixture contains the broken expression");
        let marker_end = marker + "() => broken(".len();
        assert!(
            error_ranges
                .iter()
                .any(|range| { range.start_byte < marker_end && range.end_byte > marker }),
            "{path} must record the broken expression, got ranges {:?} diagnostics {:?}",
            error_ranges
                .iter()
                .map(|range| {
                    (
                        range.start_byte,
                        range.end_byte,
                        source.get(range.start_byte..range.end_byte),
                    )
                })
                .collect::<Vec<_>>(),
            extraction.diagnostics
        );
    }

    // Vue's grammar keeps `{{ }}` and a quoted directive as text. `onclick={() =>`
    // is a different shape: `>` inside the unquoted value can make the outer
    // grammar Partial on its own, so it does not prove this walk ran.
    let vue_source = "<template>\n\
         <p class=\"fine\">{{ broken( }}</p>\n\
         <button @click=\"() => also(\">Go</button>\n\
         <p>{{ copyText(name) }}</p>\n\
         </template>\n";
    let vue = extract_file("Expr.vue", vue_source);
    let ParseOutcome::Partial { error_ranges, .. } = &vue.parse_outcome else {
        panic!(
            "Vue must not stay Clean over an unread expression, got {:?}",
            vue.parse_outcome
        );
    };
    for marker in ["broken(", "also("] {
        let start = vue_source.find(marker).expect(marker);
        let end = start + marker.len();
        assert!(
            error_ranges
                .iter()
                .any(|range| range.start_byte < end && range.end_byte > start),
            "Vue did not record {marker}: {error_ranges:?} {:?}",
            vue.diagnostics
        );
    }
    assert!(
        vue.calls.iter().any(|call| call.callee_name == "copyText"),
        "a later Vue interpolation is still a call: {:?}",
        vue.calls
    );

    let vue_ok = "<template>\n\
         <p class=\"not js (\">{{ ok() }}</p>\n\
         <button @click=\"() => send()\">Go</button>\n\
         </template>\n";
    let vue_good = extract_file("Ok.vue", vue_ok);
    assert!(
        matches!(vue_good.parse_outcome, ParseOutcome::Clean),
        "a well-formed Vue expression stays Clean, and a plain attribute is not one: {:?}",
        vue_good.parse_outcome
    );
    assert!(
        vue_good.calls.iter().any(|call| call.callee_name == "ok"),
        "{{{{ ok() }}}} must be a call: {:?}",
        vue_good.calls
    );
    assert!(
        vue_good.calls.iter().any(|call| call.callee_name == "send"),
        "@click must be a call: {:?}",
        vue_good.calls
    );

    let good = extract_file("Ok.svelte", "<button onclick={() => ok()}>Go</button>\n");
    assert!(
        matches!(good.parse_outcome, ParseOutcome::Clean),
        "a well-formed expression stays Clean: {:?}",
        good.parse_outcome
    );
    assert!(
        good.calls.iter().any(|call| call.callee_name == "ok"),
        "a well-formed expression is still a call: {:?}",
        good.calls
    );

    // The walk must not stop at the broken expression: the handler after it
    // was still parsed, and the file still says the broken one was not clean.
    let mixed = extract_file(
        "Mixed.svelte",
        "<button onclick={() => broken(}>Go</button>\n\
         <button onclick={() => copyText(name)}>Go</button>\n",
    );
    assert!(
        matches!(mixed.parse_outcome, ParseOutcome::Partial { .. }),
        "a later valid handler does not make the broken one Clean: {:?}",
        mixed.parse_outcome
    );
    assert!(
        mixed
            .calls
            .iter()
            .any(|call| call.callee_name == "copyText"),
        "the handler after a broken expression is still a call: {:?}",
        mixed.calls
    );
}

/// Vue `{{ }}` and a quoted directive do not include a Svelte-style wrapper
/// brace. The `{` in `:class="{ active: isActive }"` is the object. Reading it
/// as a statement block, or peeling it off, marks a well-formed file Partial.
#[test]
fn a_vue_object_binding_stays_clean() {
    let source = "<template>\n\
        <div :class=\"{ active: isActive, 'text-danger': hasError }\"></div>\n\
        <p :style=\"{ color: activeColor, fontSize: fontSize + 'px' }\"></p>\n\
        <p>{{ { label: title } }}</p>\n\
        </template>\n";
    let extraction = extract_file("Bind.vue", source);
    assert!(
        matches!(extraction.parse_outcome, ParseOutcome::Clean),
        "a Vue object binding must stay Clean: {:?} {:?}",
        extraction.parse_outcome,
        extraction.diagnostics
    );
    for name in ["isActive", "hasError", "activeColor", "fontSize", "title"] {
        let span = extraction
            .references
            .iter()
            .find(|reference| reference.name == name)
            .map(|reference| &reference.span)
            .or_else(|| {
                extraction
                    .calls
                    .iter()
                    .find(|call| call.callee_name == name)
                    .map(|call| &call.span)
            })
            .unwrap_or_else(|| {
                panic!(
                    "{name} must be read from the object, refs {:?} calls {:?}",
                    extraction
                        .references
                        .iter()
                        .map(|reference| reference.name.as_str())
                        .collect::<Vec<_>>(),
                    extraction
                        .calls
                        .iter()
                        .map(|call| call.callee_name.as_str())
                        .collect::<Vec<_>>()
                )
            });
        assert_eq!(
            source.get(span.start_byte..span.end_byte),
            Some(name),
            "{name} must slice the outer file, not the parenthesis added for the parser"
        );
    }

    let broken = extract_file(
        "BrokenBind.vue",
        "<template>\n<div :class=\"{ active: broken( }\"></div>\n</template>\n",
    );
    assert!(
        matches!(broken.parse_outcome, ParseOutcome::Partial { .. }),
        "a broken object binding is still not Clean: {:?}",
        broken.parse_outcome
    );

    let svelte = extract_file(
        "Bind.svelte",
        "<button onclick={{ active: isActive, 'text-danger': hasError }}>Go</button>\n",
    );
    assert!(
        matches!(svelte.parse_outcome, ParseOutcome::Clean),
        "a Svelte object handler must stay Clean: {:?} {:?}",
        svelte.parse_outcome,
        svelte.diagnostics
    );
    let svelte_span = svelte
        .references
        .iter()
        .find(|reference| reference.name == "isActive")
        .map(|reference| reference.span.clone())
        .or_else(|| {
            svelte
                .calls
                .iter()
                .find(|call| call.callee_name == "isActive")
                .map(|call| call.span.clone())
        });
    let svelte_source =
        "<button onclick={{ active: isActive, 'text-danger': hasError }}>Go</button>\n";
    assert_eq!(
        svelte_span
            .as_ref()
            .and_then(|span| { svelte_source.get(span.start_byte..span.end_byte) }),
        Some("isActive"),
        "the Svelte object must slice isActive out of the file: {svelte_span:?}"
    );
}

/// The registry is the single authority for what may be embedded where.
///
/// Liquid's `LanguageSpec.embedded` names `html`, `javascript` and `css`; it
/// does not name TypeScript. A `<script lang="ts">` in a `.liquid` file is
/// therefore refused — visibly, with its byte range recorded — rather than
/// parsed by a grammar the registry does not permit there. The same block in a
/// `.svelte` file, whose spec *does* name TypeScript, is extracted. Nothing but
/// the registry distinguishes the two.
#[test]
fn the_permitted_embedded_languages_come_from_the_registry() {
    let block =
        "<script lang=\"ts\">\nexport function typed(n: number): number { return n; }\n</script>\n";

    let svelte = extract_file("a.svelte", block);
    assert!(
        declared_names(&svelte).contains(&"typed"),
        "Svelte's registry entry permits TypeScript, so the block is extracted: {:?}",
        declared_names(&svelte)
    );

    let liquid = extract_file("a.liquid", block);
    assert!(
        !declared_names(&liquid).contains(&"typed"),
        "Liquid's registry entry does not permit TypeScript; the block must not be parsed as it"
    );
    assert!(
        matches!(liquid.parse_outcome, ParseOutcome::Partial { .. }),
        "a region the registry forbids is unread text, and the file must say so: {:?}",
        liquid.parse_outcome
    );
    assert!(
        liquid
            .diagnostics
            .iter()
            .any(|note| note.contains("typescript") && note.contains("not permit")),
        "the refusal must name the language and say the registry refused it: {:?}",
        liquid.diagnostics
    );
}

/// A `type` that names data rather than code is a correct answer, not a failure.
///
/// `type="application/json"` and `type="importmap"` are not executed as script
/// by a browser either. Recording them as unparsed regions would put a `Partial`
/// outcome on every page that carries an import map.
#[test]
fn a_non_script_type_is_not_an_error() {
    let source = "<script type=\"application/json\">{\"a\": 1}</script>\n<p>x</p>\n";
    let extraction = extract_file("Data.svelte", source);
    assert!(
        matches!(extraction.parse_outcome, ParseOutcome::Clean),
        "a JSON payload is not a script that failed to parse: {:?}",
        extraction.parse_outcome
    );
    assert_eq!(declared_names(&extraction), Vec::<&str>::new());
    assert!(extraction.diagnostics.is_empty());
}

/// An empty `<script src="…">` declares nothing and that is the whole answer.
#[test]
fn a_source_only_script_element_is_a_clean_empty_answer() {
    let extraction = extract_file("Ref.svelte", "<script src=\"./x.js\"></script>\n<p>x</p>\n");
    assert!(
        matches!(extraction.parse_outcome, ParseOutcome::Clean),
        "got {:?}",
        extraction.parse_outcome
    );
    assert!(extraction.diagnostics.is_empty());
}

/// Two script blocks in one file are one namespace, so a call in the second
/// joins a declaration in the first.
#[test]
fn declarations_and_calls_join_across_two_script_blocks() {
    let source = "<script context=\"module\">\nexport function moduleHelper() { return 1; }\n</script>\n\
                  <script>\n  function instance() { return moduleHelper(); }\n</script>\n<p>hi</p>\n";
    let extraction = extract_file("Two.svelte", source);

    assert_single_file_node(&extraction);
    let names = declared_names(&extraction);
    assert!(
        names.contains(&"moduleHelper") && names.contains(&"instance"),
        "both blocks contribute declarations, got {names:?}"
    );
    let call = extraction
        .calls
        .iter()
        .find(|call| call.callee_name == "moduleHelper")
        .expect("the call from the second block to the first is recorded");
    assert_eq!(
        call.caller_symbol.as_deref(),
        Some("Two.svelte::instance"),
        "both blocks mint names in the same file namespace"
    );
    assert_every_span_is_inside(&extraction, source);
}

/// Liquid tags inside a script body split the element across two
/// `template_content` runs. The honest answer is that this build cannot read
/// the block — not a body that stops at the tag.
#[test]
fn an_unterminated_liquid_script_is_reported_rather_than_guessed() {
    let source =
        "<script>\n  var cart = {{ cart | json }};\n  function go() { return cart; }\n</script>\n";
    let extraction = extract_file("split.liquid", source);

    assert!(
        !declared_names(&extraction).contains(&"go"),
        "a block whose end was never found must not yield a truncated body's declarations"
    );
    assert!(
        matches!(extraction.parse_outcome, ParseOutcome::Partial { .. }),
        "unread bytes must not report Clean: {:?}",
        extraction.parse_outcome
    );
    assert!(
        extraction
            .diagnostics
            .iter()
            .any(|note| note.contains("unterminated <script>")),
        "got {:?}",
        extraction.diagnostics
    );
}

/// R7 — the count travels with the truncation, computed where the truncating
/// happens, and the bytes nobody read are recorded on the outcome.
#[test]
fn regions_past_the_cap_are_counted_and_their_range_recorded() {
    let mut source = String::new();
    let blocks = 300;
    for index in 0..blocks {
        source.push_str(&format!(
            "<script>\n  function fn{index}() {{ return {index}; }}\n</script>\n"
        ));
    }
    let extraction = extract_file("Many.svelte", &source);

    let declared = declared_names(&extraction).len();
    assert_eq!(
        declared, 256,
        "exactly the capped number of regions may contribute declarations"
    );
    assert!(
        extraction
            .diagnostics
            .iter()
            .any(|note| note.contains("300") && note.contains("256") && note.contains("44")),
        "the diagnostic must carry located, extracted and dropped counts: {:?}",
        extraction.diagnostics
    );
    match &extraction.parse_outcome {
        ParseOutcome::Partial { error_ranges, .. } => {
            assert!(
                error_ranges
                    .iter()
                    .all(|range| source.get(range.start_byte..range.end_byte).is_some()),
                "the dropped regions' range must index the outer file"
            );
        }
        other => panic!("dropped regions are unread bytes and must not report Clean: {other:?}"),
    }
    assert_every_span_is_inside(&extraction, &source);
}

/// R4 — two extractions of one file are byte-identical.
#[test]
fn embedded_extraction_is_deterministic() {
    for (path, source) in [
        ("src/Summary.svelte", SVELTE),
        ("src/Summary.vue", VUE),
        ("src/pages/index.astro", ASTRO),
        ("sections/cart.liquid", LIQUID),
    ] {
        let first = serde_json::to_string(&extract_file(path, source)).expect("serialisable");
        let second = serde_json::to_string(&extract_file(path, source)).expect("serialisable");
        assert_eq!(first, second, "{path} must extract identically twice");
    }
}

/// The cache key must change when what a cached payload *means* changes.
///
/// Two things changed at once. The schema version is bumped because a stored
/// v29 payload for any of these four languages is the outer grammar's answer
/// alone — one `File` node under a `Clean` outcome — and reusing it would leave
/// every component in the tree symbol-less while looking freshly indexed. And a
/// `.svelte` payload now depends on the *TypeScript* grammar, so the identity
/// has to name it: keying on `tree-sitter-svelte-ng` alone would serve those
/// rows back unchanged across a TypeScript grammar bump that changes all of
/// them.
#[test]
fn the_cache_identity_covers_the_embedded_grammars() {
    use devmap_extract::cache::{grammar_version_for, EXTRACTION_SCHEMA_VERSION};

    // An exact pin, deliberately: it is the tripwire that makes somebody read
    // `EXTRACTION_SCHEMA_VERSION`'s doc comment and write a rationale paragraph
    // before changing what a cached payload contains. It has fired four times
    // — 30 -> 31 for reading `<script>` blocks, 31 -> 32 for W1.2's heritage
    // references and W3.3's wiring annotations, 32 -> 33 for W0.3 move 2's import
    // extraction across nineteen grammar keys, and for declining to parse
    // minified bundles, and 33 -> 34 for X40. The additive ones are exactly why
    // each needed the bump: an additive change leaves a stale row looking
    // perfectly complete. The subtractive ones are the sharper case — a v32 row
    // for a bundle can hold several hundred `Clean` symbols this build no
    // longer claims, and `Clean` is cache-admitted, so without the bump they
    // would be served indefinitely.
    //
    // v34 is both at once: `scope_locals` gains a callable's type parameters,
    // so a v33 row *asserts* that a generic function binds no `T`, and
    // `references` loses the inferred-type placeholder `_`, so a v33 row still
    // holds one per turbofish argument. Both feed the unresolved classifier,
    // and a stale row makes it answer with the old tier while looking fresh.
    //
    // v35 is the subtractive kind again: a v34 row for a `.rs` file carries
    // one import per `use` whose module specifier is the statement's own
    // source text, which matches no file and binds no name. Served warm, it
    // reports zero `Imports` edges and zero `External` classifications for
    // every Rust file, and both look like findings rather than stale rows.
    //
    // v36 changes the *meaning* of a field rather than its presence:
    // `receiver_expr` becomes the receiver's identity instead of a copy of its
    // source text, so a v35 row and a v36 row spell the same receiver two ways
    // and every grouping over the column splits silently across the boundary.
    // v37 is the exemption kind: the wiring annotations a file carries change,
    // and a wiring annotation is what removes a file or a symbol from the
    // dead-code answer. A stale one is worse than a stale fact — it either
    // hides a real finding or publishes a delete-this verdict about code a
    // framework reaches, and nothing about the row looks old.
    //
    // v39 is the v33 shape again, for the two languages v33 left out: Swift
    // `import` and shell `source` / `.`. A v38 `.swift` row has an empty import
    // list under a capability bit that now claims the language is covered, so
    // a warm cache answers "nothing imports this file" and "Foundation was
    // never found" with the confidence of a fresh extraction.
    //
    // v40 changes two Swift identities a v39 row asserts as complete: a nested
    // enum's owner path, and `assigned_to` on a parameter Type reference. A
    // warm v39 row keeps the nested enum confident-dead and every typed
    // `reader.read()` AmbiguousGlobal, both looking freshly examined.
    //
    // v42 parses `onclick={() => copyText(name)}` as a Call. A v41 row
    // still reports those handlers dead.
    //
    // v43 publishes methods on objects an exported factory returns, treats
    // Vite/Rollup plugin methods as RuntimeEntryPoints, and vendors
    // `src-tauri/framework/`. A v42 row still reports those methods dead and
    // those copies unwired.
    //
    // v44 carries the file-liveness annotations. A warm v43 row still reports
    // shebang scripts, package markers and testdata as unwired.
    //
    // v45 records `Foo<T>` as a Type use of `Foo`. A v44 row still reports a
    // type alias used only as a generic constructor confidently dead.
    //
    // v46 records the enclosing callable as `parent_symbol` of a nested
    // `const walk = () => {}`. A v45 row parents those arrows on the file.
    // v47 preserves notebook completeness and remaps the complete parsed
    // payload through actual raw JSON source positions.
    //
    // v48 adds LocalBinding.declared_type / initializer, Go field Type refs,
    // stronger Python isinstance/annotation Type uses, and Svelte rune Calls.
    // A warm v47 row has none of those and still looks complete.
    //
    // v49 records dsl.Matcher Go parameters as RuntimeEntryPoint wiring.
    // v50 invalidates resolver-origin classifications even for unchanged
    // source: explicit imports/local bindings outrank builtin/prelude tables,
    // and a bare self value no longer supplies Rust module-path evidence.
    // v51 rebuilds the classification of captured receivers using their exact
    // binding facts; unchanged v50 generations otherwise keep stale globals.
    // v52 drops the second `Name` reference a call's own callee already
    // accounts for. Eleven of the twenty languages with a call extractor were
    // measured emitting one, so a warm v51 row still counts a Rust method call
    // as two attribution sites — and files the second as a failure even where
    // the first resolved.
    // v53 reduces a receiver past a leading `&`, `*` or `!` when what follows
    // is a plain path. A v52 row records `*path` and `!Self`, whose leftmost
    // segment is an operator, so the binding that would have typed the
    // receiver is invisible to the rung that needs it.
    // v54 reads a declared field's type in every grammar that declares one. A
    // v53 row holds none for a `<script lang="ts">` class field, so a receiver
    // typed only by one stays uninferred until the file is re-extracted.
    // v55 resolves a Rust call receiver of exactly `super` against the inline
    // module it is written inside, in both the call and macro-argument arms. A
    // v54 row records `super` for `mod tests { super::f() }` and for a
    // file-level `super::f()` alike, so the resolver could only refuse both and
    // every function reached that way looked uncalled.
    // v56 records a Rust `pub use` as an **export** and not only as an import.
    // A v55 row carries no export for it at all, so the re-export chain has no
    // Rust input and a crate root's republished surface stays invisible —
    // which is every `pub use` in every `lib.rs` in this workspace.
    // v57 exempts a method declared in an object literal handed to a call. A
    // v56 row has no wiring for it, so every callback interface outside the two
    // name allowlists — xterm's `ILinkProvider` is the measured case — stays
    // confidently dead at the tier whose contract is "safe to act on".
    //
    // v58 records two wiring surfaces that were not in the payload at all — a
    // shell `source` now carries the glob marker, and a `build.rs` emits a
    // dynamic-reference form per `cargo:rerun-if-changed=` — and drops one
    // reference that should never have been there, a Go struct-literal field
    // key. A v57 row has neither addition and keeps the spurious reference.
    //
    // v59 adds an import for every Python module loaded by file path.
    //
    // v60 records a Go file's unexported field and interface-method names.
    // A v59 row has none, and the unexported-selector rung abstains for its
    // whole package rather than read the absence as "no namesake".
    //
    // v61 reads Python path constants and parameterised path loaders.
    //
    // v62 records the directories a Python file puts on `sys.path`.
    //
    // v63 records in-function `sys.path` inserts as scoped vetoes.
    //
    // v64 drops the spurious local binding a C++ template callee or template
    // type use produced, and annotates a Python function decorated with a
    // parameter of its enclosing callable.
    //
    // v65 references the scope of `T::m` and records the calls inside a
    // function-like macro body.
    //
    // v66 emits every Python module-scope binding and the module bindings and
    // type aliases other shapes dropped, reads import names off the tree, and
    // stops a module binding from shadowing its own module-level reads.
    //
    // v68 stops a JSX tag, a C# member access and similar `name` fields from
    // binding a local, and binds wrapped callbacks (`useCallback(() => …)`) as
    // functions.
    //
    // v69 records each callable's written return type and binds a single-name
    // Go `var`/`const` spec's initializer to its name.
    //
    // v70 is the merge of the 67/68/69 lanes under a number none of them used.
    //
    // v71 adds the resolver-precision lane's v67: Rust function headers, Rust
    // locals typed from their own binders, and a Go `var w T`.
    //
    // v72 adds the MCP-parity lane's v67: route middleware (Express and Go)
    // and Go routes; a row without it says no producer ran for either.
    //
    // v73 references the type a Rust struct literal constructs.
    //
    // v74 binds the names a CommonJS `require` declares.
    //
    // v75 records string literals and the uses of a Rust module-level const.
    // extraction-recall and metal-kernels both stamped 75 on payloads that
    // are not this one.
    //
    // v76 is v73, v74 and the literal half of v75 together.
    //
    // v77 adds macro-stamped C-family functions (Metal kernels stamped by a
    // `KERNEL(name, …)` table) and `EntryName` string references.
    //
    // v78 was stamped twice: once for withholding a secret file's literal
    // values, docstrings and string-made references, once for the dead-policy
    // card's extractor fixes. v79 carries both.
    //
    // v80 records which error regions hold no name.
    //
    // v81 records the Rust facts the receiver and path rules read (inline
    // modules, `Deref` targets, implicit calls) and the calls a local
    // `macro_rules!` makes.
    //
    // v82 records a Go file's declarations, local scopes and call receivers as
    // structured facts (`go_facts`).
    //
    // v83 records the TypeScript workspace-package map, member-qualified ids for
    // class-field and object-literal members, and `export default` as an export
    // named `default`.
    //
    // v84 binds Swift and Kotlin parameters as local bindings.
    //
    // v85 records the implicit `__enter__` call of a Python `with Class(..)`.
    //
    // v86 records Swift protocol requirements as symbols and scope-aware Swift
    // locals.
    //
    // v87 is the Kotlin accuracy payload (typed parameters and properties, scope
    // functions, `package` headers, Android manifests, Ruby attributes).
    //
    // v88 is the dead-policy lane's payload (Rust/Kotlin/Swift keys, receivers
    // and module-privacy scopes, `project.pbxproj`, and a qualified JS/TS base
    // as one Heritage reference per segment).
    //
    // v89 types a Rust `dyn Trait` / `impl Trait` binding by its trait, and
    // records a literal Python `importlib.import_module` as a module handle.
    //
    // v90 records Rust `macro_rules!` symbols, blanket-impl parameters, `?`
    // From candidates and calls through a same-file const fn pointer.
    // v90 records a TypeScript interface method as a symbol and a Go embedding
    // as heritage. Both are additive: a v89 row looks complete and would keep
    // serving calls through those interfaces with no method to dispatch to.
    //
    // v90 (main) is the Swift receiver-typing payload: receivers typed by a
    // same-file `typealias`, a parenthesised cast, a tuple parameter's member,
    // a type's own method return and a SwiftData fetch, with scope-aware
    // abstentions.
    //
    // v92 integrates the Rust, TypeScript/Go and Swift lanes; v93 integrates
    // main's Swift payload on top (see cache.rs).
    //
    // v100 keeps a Python file's readable module-level `sys.path` entries and
    // adds a file-wide veto row when a module-level insert's directory cannot
    // be read (see cache.rs).
    // v102 adds Svelte 5 `{@attach}` / `{...props}` / `{#each (... as T[]) as x}`
    // repairs, error-localized TS/Rust/Shell parse repairs, Rust string
    // line-continuation whitespace stripping, and JS/TS factory-returned object
    // methods + factory return shape facts (see cache.rs).
    // v103 is the L-Go lane's Go extraction changes (see cache.rs).
    // The PathPolicy lane's v103 introduces PathPolicy + rule-set stamp + consolidated is_test_path.
    // v104 is both lanes' v103 payloads together (see cache.rs).
    // v105 is the TypeScript scope changes (see cache.rs).
    // v106 adds the C-family lane: conditional C->C++ `.h` re-parse, `.C` C++
    // routing, `typedef`/`using` Struct symbols, `tu_private_statics`, C-family
    // type-vs-callable and `#if` copy disambiguation, C++ namespace IDs,
    // ObjC `-`/`+` & category IDs, and `.mm` C++ member recovery (see cache.rs).
    // v107 adds the Rust lane: `method_impls` and `cfg_attr_spans` split from
    // `cfg_spans` in `RustScopeFacts` (see cache.rs).
    // v115 adds the C# project-scoped compilation model (stamped 110 on its
    // branch): `.csproj` discovery,
    // C# field/property/parameter/local/foreach/declaration_pattern bindings,
    // `langdecl/csharp.rs` enclosing symbol routing, and `method_declaration`
    // written return types (see cache.rs).
    // v116 adds optional structured receiver chain metadata
    // (`ExtractedCall::receiver_chain`) for Java and C# and Ruby
    // `@field = Type.new` instance-variable constructor assignments (stamped 110
    // on its branch).
    // v117 repairs PHP require/use/parameter extraction alongside Composer
    // manifest discovery (unbumped on its branch).
    // v118 adds PHP namespace facts (`php_uses`, `php_namespace_scopes`,
    // `ExtractedSymbol::php_namespace`) for the namespace index (unbumped on
    // its branch).
    // v119 adds tree-sitter call extraction for Terraform, Protobuf and
    // PowerShell (stamped 110 on its branch).
    // v120 adds structure-preserving clone hashing, shingle sketches and
    // sub-function `clone_blocks` (stamped 110 on its branch).
    // v121 adds Rust/Go/TS/Python `Field` symbols and private module-level
    // `Variable` bindings (stamped 110 on its branch).
    // v122 adds durable cross-language seam facts (`process_invocations`,
    // `go_binary_hints`, `embedded_assets`, `http_client_calls`; stamped 119
    // on its branch).
    // v123 extends manifest-based `ModulePrivateScope` wiring annotations to
    // Python (`pyproject.toml`), C/C++ (`CMakeLists.txt`), and C# (`.csproj`;
    // stamped 119 on its branch).
    // v124 adds optional C++ template facts (`cpp_template_fn_facts`,
    // `cpp_call_type_args`) and C++ RAII/brace constructor extraction
    // (stamped 119 on its branch).
    // v125 adds typed `ReceiverChain` steps across Java, C#, Kotlin, Dart,
    // PHP and Ruby (stamped 119 on its branch).
    // v126 extracts Java method references and `super` calls (unbumped on
    // its branch).
    // v127 filters test paths, comments, strings and Rust `#[cfg(test)]` /
    // `#[test]` items from route extraction and adds `hyper` routes (stamped
    // 124 on its branch).
    // v128 makes bare assignment targets language-aware (write, read-write and
    // read references for mutated module globals) and fixes Swift `target`
    // writes and Go/C-family compound operators (stamped 124 on its branch).
    assert_eq!(
        // v129 adds AST-level `is_test_scoped` tagging for test files, Rust
        // `#[cfg(test)]` items and test-harness entry points (stamped 124 on its branch).
        // v130 normalizes Rust postfix `?` try-expression call receivers to the inner expression plus a `?` marker (pull request #571).
        // v131 records intermediate lowercase Rust scoped-path module segments as `TypeQualifier` with no `assigned_to` (pull request #572).
        // v132 stops Rust pattern constructors (`Some(x)`, `Ok(v)`, tuple-struct and struct patterns) on a binding wrapper's `type` field being recorded as local bindings (pull request #575).
        // v133 adds `GoFacts::member_sites` for non-call Go `selector_expression` sites.
        // v134 adds `Extraction::svelte_store_payloads` (Svelte store payload types; pull request #586).
        // v135 extends JS/TS extraction to bind array_type, container generics, predefined_type primitives, class field annotations/initializers, and literal initializers (pull request #587, stamped 134 on its branch).
        // v136 guards `name_is_shadowed_by_local` on `receiver_expr.is_none()` so qualified member reads and writes are not dropped when a local shares the member name (pull request #604);
        // v136 also extends JS/TS/Svelte extraction with JS_ELEMENT_SLOT collection element types and LocalBinding.element_of for for..of loops, array/set callbacks, and indexed reads (pull request #608);
        // v136 also makes local shadowing receiver-aware, adds member-access receiver extraction for Java field_access, C/C++ field_expression (argument/field), and C# member_access_expression, and tracks Python typed_parameter bindings in scope_locals (pull request #607).
        // v137 extends Rust binder typing to primitives, slices/arrays, direct vec!/format!/string literals, and preserves std/core/alloc prefixes on associated-call hints (pull request #609, stamped 136 on its branch).
        // v138 skips bare in-scope Rust generic type parameters in Type references and param_type_bindings and stops adding Rust type parameters to value scope_locals.
        // v139 routes standalone HTML <script> blocks through embedded JS/TS/TSX extraction and synthesizes static local <script src> imports.
        // v140 extracts Svelte 5 rune generic type arguments, unwraps transparent rune initializers, extracts general typed $props() destructuring types, and populates LocalBinding.element_of for Svelte {#each} item bindings.
        // v141 records TypeScript object type alias property_signature members as Field symbols, FieldType entries and JS_ELEMENT_SLOT element bindings (pull request #667).
        // v142 populates LocalBinding.element_of and RUST_ELEMENT_SLOT for Rust collection fields/loops/closures and adds Rayon par_iter* support (pull request #672, stamped 138 on its branch).
        // v143 adds Extraction::structural_shapes (factory return shapes, local initializers, structural type aliases, JSX context providers) and destructured call local initializers.
        // v144 populates Extraction::dynamic_dispatch for Python getattr(receiver, name)(...) sites.
        // v145 classifies JS/TS $constructor(...) / *.$constructor(...) factory bindings as callable Function declarations.
        // v146 extracts Rust tuple-struct positional fields ("0", "1", ...) from ordered_field_declaration_list on struct_item nodes (skipping enum_variant tuple fields).
        // v151 withdraws the declared type of a C# local declared with two types in sibling blocks and withholds HttpClientCallSite.url like a literal.
        // v153 is main's v148 (Swift parameter types, Python self.field slots, framework route roots) together with the recovered-ports v148 to v151.
        // v154 is v153 together with main's v149 (Rust macro field reads, struct-pattern fields, format-string captures, field markers).
        EXTRACTION_SCHEMA_VERSION,
        "156",
        "reading <script> blocks changes what a cached payload means, and so does \
         every later addition to it"
    );

    for language in ["svelte", "vue", "astro"] {
        let identity = grammar_version_for(language);
        assert!(
            identity.contains("tree-sitter-typescript"),
            "{language} embeds TypeScript, so its payload identity must name that grammar: \
             {identity}"
        );
        assert!(
            identity.contains("tree-sitter-javascript"),
            "{language} embeds JavaScript too: {identity}"
        );
    }
    let liquid = grammar_version_for("liquid");
    assert!(
        liquid.contains("tree-sitter-javascript"),
        "liquid embeds JavaScript: {liquid}"
    );
    assert!(
        !liquid.contains("tree-sitter-typescript"),
        "liquid's registry entry does not permit TypeScript, so its identity must not claim it: \
         {liquid}"
    );

    // A language that embeds nothing keeps a bare identity.
    let python = grammar_version_for("python");
    assert!(
        !python.contains("+embedded"),
        "a language with no embedded list gains no suffix: {python}"
    );
}

/// A Vue SFC may be written in TSX, and only Vue may.
///
/// `<script lang="tsx">` is a Vue single-file-component form its own compiler
/// accepts: Vue render functions are routinely written as JSX/TSX. The reader
/// already maps `lang="tsx"` to the registry's `tsx`, but `tsx` was in no
/// spec's `embedded` list, so the region was refused and its bytes recorded
/// unparsed — honest, and still a blackout over the whole script.
///
/// The negative half is the half worth having. Svelte and Astro are *not*
/// given `tsx`: Svelte's template is its own language and not JSX, and an
/// Astro `<script>` is plain JS/TS — Astro components that use JSX are `.jsx`
/// or `.tsx` files, which the registry already claims by extension. Permitting
/// `tsx` there would parse a region under a grammar its framework never
/// compiles it with, which is how a confidently-wrong symbol gets made.
///
/// `lang="jsx"` needs no entry: tree-sitter-javascript parses JSX, so it
/// already routes through `javascript`.
#[test]
fn a_vue_component_written_in_tsx_is_read_and_only_vue_gets_tsx() {
    const VUE_TSX: &str = r#"<template>
  <div>{{ label }}</div>
</template>

<script lang="tsx">
import { defineComponent } from 'vue';

function badge(count: number) {
  return <span class="badge">{count}</span>;
}

export default defineComponent({
  render() {
    return badge(3);
  },
});
</script>
"#;

    let extraction = extract_file("src/Badge.vue", VUE_TSX);
    let names: Vec<&str> = extraction
        .symbols
        .iter()
        .filter(|symbol| symbol.kind != SymbolKind::File)
        .map(|symbol| symbol.name.as_str())
        .collect();
    assert!(
        names.contains(&"badge"),
        "a TSX render helper in a .vue script block must be a symbol, got {names:?}"
    );
    assert!(
        extraction
            .calls
            .iter()
            .any(|call| call.callee_name == "badge"),
        "the call to the TSX helper must be recovered, got {:?}",
        extraction
            .calls
            .iter()
            .map(|c| &c.callee_name)
            .collect::<Vec<_>>()
    );
    assert!(
        matches!(extraction.parse_outcome, ParseOutcome::Clean),
        "a TSX block Vue itself compiles must not leave the file Partial, got {:?}",
        extraction.parse_outcome
    );

    // The negative: the same script block in a Svelte file stays refused.
    const SVELTE_TSX: &str = r#"<script lang="tsx">
function badge(count: number) {
  return <span class="badge">{count}</span>;
}
</script>

<h1>badge</h1>
"#;
    let svelte = extract_file("src/Badge.svelte", SVELTE_TSX);
    assert!(
        !svelte.symbols.iter().any(|symbol| symbol.name == "badge"),
        "Svelte must not be given TSX: its template is not JSX and its compiler \
         never treats a script block as TSX"
    );
}

#[test]
fn standalone_html_extracts_inline_scripts_module_imports_and_preserves_markup_selectors() {
    const HTML_PAGE: &str = r#"<!doctype html>
<html>
  <head>
    <style>
      .card { display: block; }
    </style>
    <script type="importmap">
      { "imports": { "lit": "/vendor/lit.js" } }
    </script>
    <script type="application/json" id="boot-config">
      { "env": "test", "flags": [1, 2, 3] }
    </script>
    <script src="./external.js"></script>
  </head>
  <body>
    <label for="root">Root</label>
    <div id="root" class="card" data-ready></div>
    <script>
      function initDom() {
        return document.querySelector('#root');
      }
      initDom();
    </script>
    <script type="module">
      import { bootHarness } from './harness.ts';
      bootHarness();
    </script>
    <script lang="ts">
      function typedSum(a: number, b: number): number {
        return a + b;
      }
      typedSum(1, 2);
    </script>
  </body>
</html>
"#;

    let extraction = extract_file("harness/page.html", HTML_PAGE);
    let names = declared_names(&extraction);

    assert!(
        names.contains(&"initDom"),
        "inline <script> function must be extracted, got {names:?}"
    );
    assert!(
        names.contains(&"typedSum"),
        "inline <script lang=\"ts\"> function must be extracted, got {names:?}"
    );

    let callees: Vec<&str> = extraction
        .calls
        .iter()
        .map(|call| call.callee_name.as_str())
        .collect();
    assert!(
        callees.contains(&"initDom"),
        "inline <script> call must be in extraction.calls, got {callees:?}"
    );
    assert!(
        callees.contains(&"bootHarness"),
        "module <script> call must be in extraction.calls, got {callees:?}"
    );
    assert!(
        callees.contains(&"typedSum"),
        "TypeScript <script> call must be in extraction.calls, got {callees:?}"
    );

    let import_modules: Vec<&str> = extraction
        .imports
        .iter()
        .map(|imp| imp.module_specifier.as_str())
        .collect();
    assert!(
        import_modules.contains(&"./harness.ts"),
        "module <script> ES import must be extracted, got {import_modules:?}"
    );
    assert!(
        import_modules.contains(&"./external.js"),
        "local <script src> must be synthesized into extraction.imports, got {import_modules:?}"
    );

    assert!(
        extraction.diagnostics.is_empty(),
        "application/json and importmap scripts must be skipped without diagnostics: {:?}",
        extraction.diagnostics
    );

    // Markup declarations and selector references must remain intact.
    assert!(
        names.contains(&"#root") && names.contains(&"[data-ready]") && names.contains(&".card"),
        "markup anchors and style rules must be preserved, got {names:?}"
    );
    let selector_refs: Vec<&str> = extraction
        .references
        .iter()
        .filter(|r| r.kind == devmap_extract::model::ReferenceKind::Selector)
        .map(|r| r.name.as_str())
        .collect();
    assert!(
        selector_refs.contains(&".card") && selector_refs.contains(&"#root"),
        "markup and script selector references must be preserved, got {selector_refs:?}"
    );

    let version = devmap_extract::cache::grammar_version_for("html");
    assert!(
        version.contains("tree-sitter-javascript") && version.contains("tree-sitter-typescript"),
        "html cache key must include embedded JS and TS grammar versions, got {version:?}"
    );
}
