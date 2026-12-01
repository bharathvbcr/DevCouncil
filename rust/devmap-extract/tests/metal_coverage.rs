//! Metal coverage under the C++ grammar (SC19).
//!
//! Metal has no tree-sitter grammar and is routed onto `tree-sitter-cpp` by its
//! `LanguageSpec`. The open question was never grammar availability but
//! *coverage*: how much of a real shader survives that substitution. These
//! tests pin the answer, in both directions — what Metal must recover, and what
//! must still be reported as a degraded parse.

use devmap_extract::model::ReferenceKind;
use devmap_extract::{extract_file, Extraction, ParseOutcome, SymbolKind, WiringKind};

/// A realistic shader: compute kernels with `[[buffer(n)]]` and
/// `[[thread_position_in_grid]]`, vertex/fragment stages with `[[stage_in]]`
/// and `[[position]]`, `[[attribute(n)]]` struct members, address-space
/// qualified pointers, `constexpr constant` globals, templates and namespaces.
const REALISTIC: &str = include_str!("data/realistic.metal");

fn outcome(extraction: &Extraction) -> String {
    match &extraction.parse_outcome {
        ParseOutcome::Clean => "Clean".to_string(),
        ParseOutcome::Partial { error_ranges, .. } => format!("Partial({})", error_ranges.len()),
        ParseOutcome::Failed { .. } => "Failed".to_string(),
        // Tier-2 pattern recovery. Metal is routed onto the C++ grammar, so it
        // should never reach this arm; naming it here rather than matching `_`
        // keeps that a checked expectation instead of an assumption.
        ParseOutcome::Fallback { .. } => "Fallback".to_string(),
        // Nor this one: the skip rule matches minified bundles by name and a
        // `.metal` file is not one. Named for the same reason as `Fallback`.
        ParseOutcome::Skipped { .. } => "Skipped".to_string(),
    }
}

fn declared(extraction: &Extraction) -> Vec<String> {
    extraction
        .symbols
        .iter()
        .filter(|symbol| symbol.kind != SymbolKind::File)
        .map(|symbol| format!("{:?}:{}", symbol.kind, symbol.name))
        .collect()
}

/// Every declaration in a realistic shader is recovered, and the file is not
/// reported as degraded.
///
/// The declaration list is spelled out rather than counted: a count passes just
/// as well when the extractor swaps one symbol for another, and the historical
/// failure mode here was exactly that — the frozen Python baseline names this
/// language's one fixture function `kernel`, taking the qualifier for the name.
#[test]
fn a_realistic_metal_shader_is_fully_recovered_and_parses_clean() {
    let extraction = extract_file("shaders/realistic.metal", REALISTIC);

    assert_eq!(
        outcome(&extraction),
        "Clean",
        "Metal's own declaration qualifiers are the only thing tree-sitter-cpp \
         cannot place; a file containing nothing else must not be marked degraded"
    );
    assert_eq!(
        declared(&extraction),
        vec![
            "Struct:VertexIn",
            "Struct:VertexOut",
            "Struct:Uniforms",
            "Function:luminance",
            "Function:tonemap",
            "Function:lerpValue",
            "Function:safeDivide",
            "Function:residual_add",
            "Function:reduce_max",
            "Function:blur_texture",
            "Function:scene_vertex",
            "Function:scene_fragment",
            "Function:tagged_entry",
        ],
        "every struct, helper and shader entry point must be recovered under its \
         own name — never under the qualifier that precedes it"
    );
}

/// The recovered declaration set is the same one the equivalent C++ yields.
///
/// This is the load-bearing comparison for SC19: it establishes that routing
/// Metal onto the C++ grammar costs nothing at the declaration level, so any
/// remaining shortfall (no calls, no `#include` imports, a pointer return type
/// absorbed into the name) belongs to the C family as a whole and not to Metal.
#[test]
fn metal_recovers_exactly_what_the_equivalent_cpp_recovers() {
    for (metal_source, cpp_source) in [
        (
            "kernel void entry(device float *v [[buffer(0)]]) { v[0] = 1.0f; }\n",
            "void entry(float *v) { v[0] = 1.0f; }\n",
        ),
        (
            "struct S { float a [[attribute(0)]]; };\nfragment float4 shade(S in [[stage_in]]) { return float4(in.a); }\n",
            "struct S { float a; };\nfloat4 shade(S in) { return float4(in.a); }\n",
        ),
        (
            "constexpr constant float kA = 1.0f;\nfloat after() { return kA; }\n",
            "constexpr float kA = 1.0f;\nfloat after() { return kA; }\n",
        ),
    ] {
        let metal = extract_file("a.metal", metal_source);
        let cpp = extract_file("a.cpp", cpp_source);
        assert_eq!(
            declared(&metal),
            declared(&cpp),
            "Metal and the equivalent C++ must recover the same declarations\n\
             metal: {metal_source}\ncpp:   {cpp_source}"
        );
        assert_eq!(outcome(&metal), "Clean");
        assert_eq!(outcome(&cpp), "Clean");
    }
}

/// A shader entry point records the host dispatch that reaches it; a helper in
/// the same file records nothing.
///
/// The generic C-family extractor has no visibility keyword to read and so
/// marks every declaration exported. Without this annotation an entry point and
/// a private helper are indistinguishable in the dead-code output, both landing
/// under the same blanket "Exported or exempt" — an assumption where there
/// should be evidence.
#[test]
fn a_metal_shader_entry_point_is_annotated_and_a_helper_is_not() {
    let extraction = extract_file("shaders/realistic.metal", REALISTIC);
    let annotated: Vec<(&str, &str)> = extraction
        .wiring
        .iter()
        .filter(|annotation| annotation.kind == WiringKind::RuntimeEntryPoint)
        .map(|annotation| {
            (
                annotation.target_symbol.as_str(),
                annotation.details.as_str(),
            )
        })
        .collect();

    assert_eq!(
        annotated,
        vec![
            (
                "shaders/realistic.metal::residual_add",
                "compute shader dispatched by the host by name"
            ),
            (
                "shaders/realistic.metal::reduce_max",
                "compute shader dispatched by the host by name"
            ),
            (
                "shaders/realistic.metal::blur_texture",
                "compute shader dispatched by the host by name"
            ),
            (
                "shaders/realistic.metal::scene_vertex",
                "vertex shader bound to a render pipeline by the host"
            ),
            (
                "shaders/realistic.metal::scene_fragment",
                "fragment shader bound to a render pipeline by the host"
            ),
            // `[[kernel]] void tagged_entry(...)` — the attribute spelling of the
            // same qualifier, which must not be missed for being written the
            // other legal way.
            (
                "shaders/realistic.metal::tagged_entry",
                "compute shader dispatched by the host by name"
            ),
        ],
        "exactly the kernel/vertex/fragment entry points carry a runtime-entry \
         annotation; `luminance`, `tonemap`, `lerpValue` and `safeDivide` are \
         ordinary helpers and must carry none"
    );
}

/// The constructs found in real shaders that C++ has no production for at all.
///
/// These are the three shapes a 55-file corpus of real Metal still failed on
/// after the first, simplest form of the rule was in place, and each fails
/// differently from the plain `kernel void f` case: the address-space *cast*
/// makes the grammar reject the keyword itself rather than the token after it,
/// and an atomic in an address space makes it insert a MISSING `::` with no
/// text for a length check to judge. Handling one spelling of the atomic and
/// not the other would leave the same defect half-fixed.
#[test]
fn metal_constructs_with_no_cpp_equivalent_parse_clean() {
    for (label, source, expected) in [
        (
            "address-space cast",
            "kernel void c(device bfloat *O [[buffer(0)]]) {\n  device bfloat *Ob = (device bfloat *)O;\n}\n",
            vec!["Function:c"],
        ),
        (
            "atomic in an address space",
            "kernel void a(device atomic_float *d [[buffer(0)]]) { d[0] = 1.0f; }\n",
            vec!["Function:a"],
        ),
        (
            "templated atomic in an address space",
            "kernel void t(device atomic<float> *w [[buffer(4)]]) {}\n",
            vec!["Function:t"],
        ),
        (
            "unsigned atomic in an address space",
            "kernel void u(device atomic_uint *fail [[buffer(9)]]) {}\n",
            vec!["Function:u"],
        ),
    ] {
        let extraction = extract_file("a.metal", source);
        assert_eq!(outcome(&extraction), "Clean", "{label}");
        assert_eq!(declared(&extraction), expected, "{label}");
    }
}

/// The exemption is keyed to the language, not to the grammar.
///
/// Metal and C++ both answer `"cpp"` for their grammar, so a rule written
/// against the grammar key would silently declare a genuinely broken C++ file
/// healthy. In C++, `kernel void f()` really is a syntax error.
#[test]
fn the_metal_qualifier_exemption_does_not_leak_into_cpp() {
    let source = "kernel void f(device float *v [[buffer(0)]]) {}\n";
    assert_eq!(outcome(&extract_file("a.metal", source)), "Clean");
    assert_ne!(
        outcome(&extract_file("a.cpp", source)),
        "Clean",
        "a C++ file is not entitled to Metal's qualifiers; this must stay a \
         degraded parse"
    );
    assert_ne!(outcome(&extract_file("a.cc", source)), "Clean");
    assert_ne!(outcome(&extract_file("a.c", source)), "Clean");
}

/// A Metal file that is genuinely broken still reports a degraded parse.
///
/// The exemption exists to stop one known, measured, cost-free error class from
/// permanently masking every other one. If it swallowed real breakage it would
/// do the opposite of its purpose — the point of clearing the background is
/// that a signal against it means something.
#[test]
fn real_metal_breakage_still_reports_partial() {
    for (label, source) in [
        (
            "unterminated body",
            "kernel void f(device float *v [[buffer(0)]]) {\n  v[0] = 1.0f;\n",
        ),
        (
            "garbage between declarations",
            "kernel void f(device float *v [[buffer(0)]]) {}\n@@@ ### @@@\nvoid g() {}\n",
        ),
        (
            "malformed statement inside a kernel body",
            "kernel void f(device float *v [[buffer(0)]]) {\n  v[0] = * / 3;\n}\n",
        ),
        (
            "broken parameter list after a qualifier",
            "kernel void f(device float *v [[buffer(0)]], , ,) {}\n",
        ),
        (
            "stray closing brace",
            "kernel void f(device float *v [[buffer(0)]]) {}\n}\nvoid g() {}\n",
        ),
        // This one is what the single-token bound exists for: the ERROR node
        // begins immediately after a real Metal qualifier — satisfying the
        // adjacency test — but spans multiple lines of junk. Without the bound
        // this file reports Clean.
        (
            "multi-token junk directly after a qualifier",
            "kernel\n@@@ ###\n@@@ ###\nvoid g() {}\n",
        ),
    ] {
        assert_ne!(
            outcome(&extract_file("a.metal", source)),
            "Clean",
            "{label}: genuine breakage must survive the Metal qualifier exemption"
        );
    }
}

/// The exemption reaches one type token past the qualifier and no further.
///
/// `kernel void f` errors on the token immediately after the qualifier,
/// `constant float kA` and `device float *p` one token further along. Anything
/// beyond that is no longer attributable to the qualifier, and claiming it
/// would turn a bounded exemption into a file-wide amnesty for any shader whose
/// signature happens to mention an address space.
#[test]
fn the_metal_exemption_is_bounded_to_the_qualified_declaration() {
    // Directly adjacent, and one type token away: both benign.
    assert_eq!(
        outcome(&extract_file("a.metal", "kernel void f() {}\n")),
        "Clean"
    );
    assert_eq!(
        outcome(&extract_file(
            "a.metal",
            "constexpr constant float kA = 1.0f;\nfloat after() { return kA; }\n"
        )),
        "Clean"
    );
    // A qualifier earlier in the same declaration does not license an error in
    // the body that follows it.
    assert_ne!(
        outcome(&extract_file(
            "a.metal",
            "kernel void f(device float *v [[buffer(0)]]) {\n  int x = ) ( ;\n}\n"
        )),
        "Clean",
        "an error inside the body is not attributable to the signature's qualifiers"
    );
}

/// The one shipped fixture is recovered under the shader's own name.
///
/// Recorded because the frozen Python baseline for this fixture
/// (`testdata/golden/languages/metal/nodes.json`) names the symbol `kernel` —
/// it took the qualifier for the function. The Rust port names it `add`, which
/// is the correct answer and a deliberate divergence from that baseline.
#[test]
fn the_shipped_metal_fixture_is_named_for_its_function_not_its_qualifier() {
    let extraction = extract_file(
        "main.metal",
        include_str!("../../testdata/fixtures/languages/metal/main.metal"),
    );
    assert_eq!(outcome(&extraction), "Clean");
    assert_eq!(declared(&extraction), vec!["Function:add"]);
}

/// A plain kernel, three macros, and four instantiations: one per shape the
/// grammar gives a file-scope invocation (a call expression, and an `ERROR`
/// when an argument is a type), one with the name in a later argument, and one
/// stamped through a second macro.
const STAMPED: &str = include_str!("data/stamped_kernels.metal");

fn line_of(source: &str, byte: usize) -> usize {
    source[..byte].matches('\n').count() + 1
}

/// Every kernel a file stamps with its own macro is a `Function` symbol at the
/// line of its invocation, and carries the entry-point annotation a plain
/// kernel does.
///
/// Measured on tessl before this: `encoder_attn_rows_h256_r16_g32`, stamped by
/// `ENC_ROWS_KERNEL(…)` in `kernels/encoder_attn.metal`, returned nothing from
/// `devmap_search`, while the plain `kernel void mlp_silu(` beside it did.
#[test]
fn a_macro_stamped_kernel_is_a_symbol_at_its_invocation() {
    let extraction = extract_file("kernels/stamped_kernels.metal", STAMPED);
    let stamped: Vec<(String, usize)> = extraction
        .symbols
        .iter()
        .filter(|symbol| symbol.kind == SymbolKind::Function)
        .map(|symbol| {
            (
                symbol.name.clone(),
                line_of(STAMPED, symbol.span.start_byte),
            )
        })
        .collect();
    for (name, line) in [
        ("plain_scale", 8),
        ("rows_h256_r16", 32),
        ("rows_h512_r32", 33),
        ("gate_direct_f32", 34),
        ("gate_f32", 35),
    ] {
        assert!(
            stamped.contains(&(name.to_string(), line)),
            "{name} must be a Function at line {line}: {stamped:?}"
        );
    }
    // The macro parameter that names the stamped function is not a function.
    assert!(
        !stamped.iter().any(|(name, _)| name == "NAME"),
        "{stamped:?}"
    );

    let entries: Vec<&str> = extraction
        .wiring
        .iter()
        .filter(|annotation| annotation.kind == WiringKind::RuntimeEntryPoint)
        .map(|annotation| annotation.target_symbol.as_str())
        .collect();
    for name in [
        "plain_scale",
        "rows_h256_r16",
        "rows_h512_r32",
        "gate_direct_f32",
        "gate_f32",
    ] {
        assert!(
            entries.contains(&format!("kernels/stamped_kernels.metal::{name}").as_str()),
            "{name} is a kernel the host dispatches by name: {entries:?}"
        );
    }
    assert!(
        !entries.iter().any(|entry| entry.ends_with("::twice")),
        "a helper is never an entry point: {entries:?}"
    );
}

/// The stamped kernel calls the macro that stamps it, so a change to the macro
/// body reaches every kernel it produces — including the one the grammar could
/// only parse as an `ERROR`, which recorded no call at all.
#[test]
fn a_stamped_kernel_calls_its_macro() {
    let extraction = extract_file("kernels/stamped_kernels.metal", STAMPED);
    let mut edges: Vec<(String, String)> = extraction
        .calls
        .iter()
        .filter(|call| call.callee_name.ends_with("_KERNEL") || call.callee_name.ends_with("_IMPL"))
        .map(|call| {
            (
                call.caller_symbol.clone().unwrap_or_default(),
                call.callee_name.clone(),
            )
        })
        .collect();
    edges.sort();
    let file = "kernels/stamped_kernels.metal";
    assert_eq!(
        edges,
        vec![
            (format!("{file}::GATE_KERNEL"), "GATE_IMPL".to_string()),
            (format!("{file}::gate_direct_f32"), "GATE_IMPL".to_string()),
            (format!("{file}::gate_f32"), "GATE_KERNEL".to_string()),
            (format!("{file}::rows_h256_r16"), "ROWS_KERNEL".to_string()),
            (format!("{file}::rows_h512_r32"), "ROWS_KERNEL".to_string()),
        ]
    );
}

/// A name the macro body spells itself is the same at every invocation, so it
/// is not a stamped identity; a macro defined differently in two `#if` arms is
/// not expanded at all; and an invocation inside a function body declares
/// nothing.
#[test]
fn only_names_an_invocation_supplies_are_stamped() {
    let source = "\
#define FIXED(N) kernel void fixed_name(device float *x [[buffer(0)]]) { x[0] = N; }
#if USE_A
#define TWO(NAME) kernel void NAME(device float *x [[buffer(0)]]) { x[0] = 1; }
#else
#define TWO(NAME) kernel void NAME(device float *x [[buffer(0)]]) { x[0] = 2; }
#endif
#define STEP(NAME) kernel void NAME(device float *x [[buffer(0)]]) { x[0] = 3; }
FIXED(1)
FIXED(2)
TWO(two_way)
kernel void host(device float *x [[buffer(0)]]) {
    STEP(inside_a_body);
}
static const int table[] = { STEP(in_an_initializer), 0 };
";
    let extraction = extract_file("kernels/refused.metal", source);
    let functions: Vec<&str> = extraction
        .symbols
        .iter()
        .filter(|symbol| symbol.kind == SymbolKind::Function)
        .map(|symbol| symbol.name.as_str())
        .collect();
    for refused in [
        "fixed_name",
        "two_way",
        "inside_a_body",
        "in_an_initializer",
    ] {
        assert!(!functions.contains(&refused), "{refused}: {functions:?}");
    }
    assert!(functions.contains(&"host"), "{functions:?}");
}

/// A Rust string literal that is a bare identifier is an `EntryName`
/// reference owned by the function it sits in; a message, a formatted string
/// or an escaped one is not.
#[test]
fn a_rust_kernel_name_string_is_an_entry_name_reference() {
    let source = r#"
fn rows_for(dim: usize) -> Option<(&'static str, u32)> {
    match dim {
        256 => Some(("encoder_attn_rows_h256_r16_g32", 16)),
        _ => None,
    }
}

fn dispatch(rt: &Runtime) {
    let p = rt.pipeline("mlp_silu");
    let raw = rt.pipeline(r"copy_f32");
    require(rt, "mlp_silu gate");
    log("{}", "x");
    let escaped = "tab\there";
}
"#;
    let extraction = extract_file("src/host.rs", source);
    let mut names: Vec<(String, String)> = extraction
        .references
        .iter()
        .filter(|reference| reference.kind == ReferenceKind::EntryName)
        .map(|reference| {
            (
                reference.name.clone(),
                reference.enclosing_symbol.clone().unwrap_or_default(),
            )
        })
        .collect();
    names.sort();
    names.dedup();
    assert_eq!(
        names,
        vec![
            ("copy_f32".to_string(), "src/host.rs::dispatch".to_string()),
            (
                "encoder_attn_rows_h256_r16_g32".to_string(),
                "src/host.rs::rows_for".to_string()
            ),
            ("mlp_silu".to_string(), "src/host.rs::dispatch".to_string()),
        ]
    );
}

/// `(name, owner, binding)` for every `EntryName` reference in one host file.
fn entry_names(path: &str, source: &str) -> Vec<(String, Option<String>, Option<String>)> {
    let mut found: Vec<_> = extract_file(path, source)
        .references
        .into_iter()
        .filter(|reference| reference.kind == ReferenceKind::EntryName)
        .map(|reference| {
            (
                reference.name,
                reference.enclosing_symbol,
                reference.assigned_to,
            )
        })
        .collect();
    found.sort();
    found.dedup();
    found
}

fn owned(name: &str, owner: &str) -> (String, Option<String>, Option<String>) {
    (name.to_string(), Some(owner.to_string()), None)
}

fn bound(name: &str, binding: &str) -> (String, Option<String>, Option<String>) {
    (name.to_string(), None, Some(binding.to_string()))
}

/// Every language a Metal host is written in records the kernel names it
/// writes: Swift, Objective-C, metal-cpp C++ and PyObjC Python, as Rust does —
/// each owned by its function, or bound to the top-level constant it
/// initializes. An interpolated, escaped or bytes literal names nothing.
#[test]
fn every_metal_host_language_records_its_kernel_name_strings() {
    assert_eq!(
        entry_names(
            "App/Renderer.swift",
            "let kernelName = \"swift_const\"\n\
             func build(lib: MTLLibrary) {\n\
             \x20   let f = lib.makeFunction(name: \"swift_kernel\")\n\
             \x20   let g = lib.makeFunction(name: \"swift_\\(x)\")\n\
             }\n",
        ),
        vec![
            bound("swift_const", "kernelName"),
            owned("swift_kernel", "App/Renderer.swift::build"),
        ]
    );
    assert_eq!(
        entry_names(
            "App/Renderer.m",
            "static NSString *const kName = @\"objc_const\";\n\
             void build(id lib) {\n\
             \x20   id f = [lib newFunctionWithName:@\"objc_kernel\"];\n\
             \x20   NSLog(@\"built %@\", f);\n\
             }\n",
        ),
        vec![
            bound("objc_const", "kName"),
            owned("objc_kernel", "App/Renderer.m::build"),
        ]
    );
    assert_eq!(
        entry_names(
            "src/renderer.cpp",
            "static const char *kName = \"cpp_const\";\n\
             void build(MTL::Library *lib) {\n\
             \x20   auto f = lib->newFunction(NS::String::string(\"cpp_kernel\", NS::UTF8StringEncoding));\n\
             \x20   auto e = \"tab\\there\";\n\
             }\n",
        ),
        vec![
            bound("cpp_const", "kName"),
            owned("cpp_kernel", "src/renderer.cpp::build"),
        ]
    );
    assert_eq!(
        entry_names(
            "tools/run.py",
            "KERNEL = \"py_const\"\n\
             def build(lib):\n\
             \x20   f = lib.newFunctionWithName_(\"py_kernel\")\n\
             \x20   g = lib.newFunctionWithName_(f\"py_{x}\")\n\
             \x20   h = b\"py_bytes\"\n",
        ),
        vec![
            bound("py_const", "KERNEL"),
            owned("py_kernel", "tools/run.py::build"),
        ]
    );
}

/// A Rust name string in a `const` or `static` initializer is bound to the
/// item, so the resolver can find what reads it.
#[test]
fn a_rust_const_kernel_name_is_bound_to_its_item() {
    assert_eq!(
        entry_names(
            "src/host.rs",
            "const PRIVATE: &str = \"rust_private\";\n\
             static TABLE: [(&str, u32); 1] = [(\"rust_table\", 1)];\n\
             fn f() { let p = \"rust_local\"; }\n",
        ),
        vec![
            owned("rust_local", "src/host.rs::f"),
            bound("rust_private", "PRIVATE"),
            bound("rust_table", "TABLE"),
        ]
    );
}

/// A kernel written right after function-like macro calls with no trailing
/// `;` is still an entry point, and the macro line never makes a helper one.
///
/// The shape of tessl's `kernels/utils.metal` (2026-12-01): stamping macros
/// on their own lines, then `kernel void zero_f32(`. The C++ grammar cannot
/// end the macro statement, folds the next lines into it, and the recovered
/// `function_definition` no longer begins at `kernel`. Read from the
/// declaration's first bytes, `zero_f32` came back a helper, the host's
/// `rt.pipeline("zero_f32")` bound to nothing, and `dead` listed it.
///
/// The negatives pin what the specifier walk may not do: a `kernel` in a
/// comment above a helper, in a macro's arguments, or on an earlier line
/// across a `)` never promotes the helper below it.
#[test]
fn a_kernel_after_a_semicolon_less_macro_line_is_still_an_entry_point() {
    let source = "#include <metal_stdlib>
using namespace metal;
#define MK(name, T) kernel void name(device T *x [[buffer(0)]]) { x[0] = 0; }
MK(copy_f32, float)
MK(copy_u32, uint)

kernel void zero_f32(
    device float *x [[buffer(0)]],
    uint gid [[thread_position_in_grid]])
{
    x[gid] = 0.0f;
}

MK(copy_f16, half)
[[kernel, max_total_threads_per_threadgroup(256)]] void tagged_after_macro(device float *x [[buffer(0)]]) { x[0] = 2.0f; }

MK(copy_bf16, kernel)
void helper_after_macro(device float *x) { x[0] = 1.0f; }

// launches the copy kernel
void helper_after_comment(device float *x) { x[0] = 3.0f; }
";
    let extraction = extract_file("kernels/utils.metal", source);
    let mut annotated: Vec<&str> = extraction
        .wiring
        .iter()
        .filter(|annotation| annotation.kind == WiringKind::RuntimeEntryPoint)
        .filter_map(|annotation| {
            annotation
                .target_symbol
                .strip_prefix("kernels/utils.metal::")
        })
        .collect();
    annotated.sort_unstable();
    for entry in ["zero_f32", "tagged_after_macro"] {
        assert!(
            annotated.contains(&entry),
            "{entry} is a kernel and must carry a runtime-entry annotation: {annotated:?}"
        );
    }
    for helper in ["helper_after_macro", "helper_after_comment"] {
        assert!(
            !annotated.contains(&helper),
            "{helper} is an ordinary helper and must carry none: {annotated:?}"
        );
    }
}

/// The specifier walk stops at a preprocessor line and never reads a string.
///
/// A `kernel` that is a macro's value (`#define STAGE kernel`), a `#if`
/// condition, or the text of a string inside an attribute group
/// (`[[deprecated("kernel")]]`) is not a qualifier on the declaration below
/// it, and must not make that declaration an entry point.
#[test]
fn a_kernel_in_a_directive_or_a_string_never_promotes_a_helper() {
    let source = "#include <metal_stdlib>
using namespace metal;
#define STAGE kernel
void helper_after_define(device float *x) { x[0] = 4.0f; }

[[deprecated(\"kernel\")]] void helper_with_string_attribute(device float *x) { x[0] = 5.0f; }

#if kernel
void helper_under_if(device float *x) { x[0] = 6.0f; }
#endif

#pragma kernel
void helper_after_pragma(device float *x) { x[0] = 7.0f; }

kernel void still_a_kernel(device float *x [[buffer(0)]]) { x[0] = 8.0f; }

[[max_total_threads_per_threadgroup(1'024), kernel]] void kernel_after_digit_separator(device float *x [[buffer(0)]]) { x[0] = 9.0f; }
";
    let extraction = extract_file("kernels/directives.metal", source);
    let annotated: Vec<&str> = extraction
        .wiring
        .iter()
        .filter(|annotation| annotation.kind == WiringKind::RuntimeEntryPoint)
        .filter_map(|annotation| {
            annotation
                .target_symbol
                .strip_prefix("kernels/directives.metal::")
        })
        .collect();
    for kernel in ["still_a_kernel", "kernel_after_digit_separator"] {
        assert!(
            annotated.contains(&kernel),
            "{kernel} is a kernel and must still be found: {annotated:?}"
        );
    }
    for helper in [
        "helper_after_define",
        "helper_with_string_attribute",
        "helper_under_if",
        "helper_after_pragma",
    ] {
        assert!(
            !annotated.contains(&helper),
            "{helper} is an ordinary helper and must carry none: {annotated:?}"
        );
    }
}
