//! Regression coverage for C, C++, Objective-C, CUDA and Metal extraction.
//!
//! Two family-wide defects motivated this file, both measured on real code
//! before being fixed:
//!
//! 1. **No C-family call was extracted at all.** The family reached
//!    `extract_node`'s generic arm, which emits declarations and nothing else,
//!    so a 183-file first-party corpus produced **0** `Calls` edges and a
//!    9,082-file C++ header corpus produced 0. Every consumer of the call graph
//!    — `impact`, `trace`, dead code, the PDG — answered for the whole family
//!    from nothing.
//! 2. **No C-family symbol could be reported dead.** `generic_is_exported`
//!    falls back to `!name.starts_with('_')`, which answered `true` for 1,393
//!    of 1,464 C-family symbols on that corpus, so every one was exempt.
//!    Separately, `callable_binding_name` looks for a `name` field no C-family
//!    declaration carries, so every reference and call made inside a C-family
//!    function was attributed to the *file* rather than to the function: all
//!    117 C-family `References` edges on that corpus had the file as source.

use devmap_extract::extract_file;
use devmap_extract::model::*;
use std::collections::HashSet;

fn callees(extraction: &Extraction) -> Vec<&str> {
    extraction
        .calls
        .iter()
        .map(|call| call.callee_name.as_str())
        .collect()
}

fn symbol_names(extraction: &Extraction) -> Vec<&str> {
    extraction
        .symbols
        .iter()
        .map(|symbol| symbol.qualified_name.as_str())
        .collect()
}

/// Every C-family grammar must extract calls.
///
/// Pre-fix this asserted nothing that could pass: `extraction.calls` was empty
/// for all five languages. Metal is included because it borrows the C++ grammar
/// and is therefore the language most likely to be missed by a fix aimed at
/// C++ alone.
#[test]
fn every_c_family_language_extracts_calls() {
    for (path, source, expected) in [
        (
            "unit.c",
            "int helper(int a){return a;}\nint run(void){ return helper(1); }\n",
            "helper",
        ),
        (
            "unit.cpp",
            "int helper(int a){return a;}\nint run(){ return helper(1); }\n",
            "helper",
        ),
        (
            "unit.m",
            "@implementation Foo\n- (int)run { return cHelper(1); }\n@end\n",
            "cHelper",
        ),
        (
            "unit.cu",
            "__device__ int helper(int a){return a;}\n__global__ void kern(){ helper(1); }\n",
            "helper",
        ),
        (
            "unit.metal",
            "float helper(float a){ return a; }\nkernel void reduce(){ helper(1.0); }\n",
            "helper",
        ),
        (
            "unit.mm",
            "int helper(int a){return a;}\nint run(){ return helper(1); }\n",
            "helper",
        ),
        (
            "unit.cuh",
            "__device__ int helper(int a){return a;}\n__device__ int run(){ return helper(1); }\n",
            "helper",
        ),
    ] {
        let extraction = extract_file(path, source);
        assert!(
            callees(&extraction).contains(&expected),
            "{path}: the C family must extract calls; got {:?}",
            callees(&extraction)
        );
    }
}

/// Every C++ call shape a real codebase uses.
///
/// Each of these recorded either nothing or a whole expression as the callee
/// before the fix. They are asserted together because they share one owner,
/// `split_call_target`, and fixing one shape while leaving another is the
/// failure mode SC26 recorded for Rust.
#[test]
fn cpp_call_shapes_all_name_the_callee() {
    let extraction = extract_file(
        "shapes.cpp",
        concat!(
            "namespace ns { int nsFn(int); }\n",
            "template <typename T> T tmplFn(T);\n",
            "struct S { int method(int); static int stat(int); };\n",
            "int freeFn(int);\n",
            "int driver(S s, S* p, int (*fp)(int)) {\n",
            "  int a = freeFn(1);\n",
            "  int b = s.method(2);\n",
            "  int c = p->method(3);\n",
            "  int d = ns::nsFn(4);\n",
            "  int e = tmplFn<int>(5);\n",
            "  int f = S::stat(6);\n",
            "  int g = fp(7);\n",
            "  int h = (*fp)(8);\n",
            "  S* made = new S();\n",
            "  return a+b+c+d+e+f+g+h;\n",
            "}\n",
        ),
    );
    let found: HashSet<&str> = callees(&extraction).into_iter().collect();
    for expected in [
        "freeFn", "method", "nsFn", "tmplFn", "stat",
        "fp", // function pointer, plain and deref
        "S",  // `new S()` constructs S
    ] {
        assert!(
            found.contains(expected),
            "call shape for {expected:?} must name its callee; got {found:?}"
        );
    }
    // A namespaced or static-member call keeps its qualifier as the receiver,
    // which is what lets resolution find the owning type rather than guessing.
    let receiver_of = |callee: &str| -> Option<String> {
        extraction
            .calls
            .iter()
            .find(|call| call.callee_name == callee)
            .and_then(|call| call.receiver_expr.clone())
    };
    assert_eq!(receiver_of("nsFn").as_deref(), Some("ns"));
    assert_eq!(receiver_of("stat").as_deref(), Some("S"));
    assert_eq!(receiver_of("method").as_deref(), Some("s"));
    // No callee may keep type arguments or a whole path in its name.
    for callee in callees(&extraction) {
        assert!(
            !callee.contains('<') && !callee.contains("::") && !callee.contains('*'),
            "a callee must be a name, not an expression: {callee:?}"
        );
    }
}

/// A call made inside a C-family function is attributed to that function.
///
/// Pre-fix `callable_binding_name` read a `name` field that no C-family
/// declaration has, so `caller_symbol` was `None` and every call and reference
/// was recorded against the file. That is the SC9/SC10 unjoinable-edge shape:
/// a traversal out of a C function node found none of its calls.
#[test]
fn a_c_family_call_names_its_enclosing_function() {
    let extraction = extract_file(
        "scope.c",
        "int helper(int a){return a;}\nint caller(void){ return helper(1); }\n",
    );
    let call = extraction
        .calls
        .iter()
        .find(|call| call.callee_name == "helper")
        .expect("the call must be extracted at all");
    assert_eq!(
        call.caller_symbol.as_deref(),
        Some("scope.c::caller"),
        "a call inside a function belongs to the function, not to the file"
    );
}

/// Identity and call scope must agree for every C-family callable.
///
/// SC14 recorded that deriving a member's identity and its call scope through
/// two independent walks is what makes them silently disagree, and SC9/SC10
/// recorded the cost: edges naming a source symbol no node carries. This asserts
/// the invariant directly — for an in-class definition, an out-of-line
/// definition, and an Objective-C method.
#[test]
fn every_c_family_call_source_matches_a_real_symbol() {
    for (path, source) in [
        (
            "member.cpp",
            concat!(
                "int helper(int);\n",
                "struct S {\n",
                "  int inClass(int a) { return helper(a); }\n",
                "  int outOfLine(int a);\n",
                "};\n",
                "int S::outOfLine(int a) { return helper(a); }\n",
            ),
        ),
        (
            "member.m",
            concat!(
                "@implementation Foo\n",
                "- (int)a:(int)x b:(int)y { return cHelper(x); }\n",
                "- (int)run { return [self a:1 b:2]; }\n",
                "@end\n",
            ),
        ),
        (
            "free.cu",
            "__device__ int helper(int);\n__global__ void kern(){ helper(1); }\n",
        ),
    ] {
        let extraction = extract_file(path, source);
        let identities: HashSet<&str> = symbol_names(&extraction).into_iter().collect();
        assert!(
            !extraction.calls.is_empty(),
            "{path}: expected calls to exist"
        );
        for call in &extraction.calls {
            let Some(caller) = call.caller_symbol.as_deref() else {
                continue; // file scope is legitimate
            };
            assert!(
                identities.contains(caller),
                "{path}: call to {:?} names source {caller:?}, which matches no symbol: {identities:?}",
                call.callee_name
            );
        }
    }
}

/// An out-of-line C++ member definition is the same symbol as its declaration.
///
/// `int S::outOfLine(int)` previously became `file::S::outOfLine` — a name
/// carrying `::`, which no `s.outOfLine()` call site can ever match, so the
/// definition was unreachable and would have become a dead-code candidate the
/// moment C-family visibility started meaning anything.
#[test]
fn an_out_of_line_member_definition_is_owned_by_its_type() {
    let extraction = extract_file(
        "outofline.cpp",
        "struct S { int m(int a); };\nint S::m(int a) { return a; }\nnamespace ns { struct T { void q(); }; }\nvoid ns::T::q() {}\n",
    );
    let names = symbol_names(&extraction);
    assert!(
        names.contains(&"outofline.cpp::S.m"),
        "an out-of-line member belongs to its type: {names:?}"
    );
    assert!(
        names.contains(&"outofline.cpp::ns.T.q"),
        "a namespaced out-of-line member keeps its dot-joined namespace and type: {names:?}"
    );
    for name in &names {
        assert!(
            !name.trim_start_matches("outofline.cpp::").contains("::"),
            "a qualified declarator must be split, not kept as a name: {name:?}"
        );
    }
}

/// Visibility comes from the header, not from the identifier's first character.
///
/// `generic_is_exported`'s fallback is `!name.starts_with('_')`, which made
/// 1,393 of 1,464 C-family symbols "exported" and therefore exempt from
/// dead-code reporting. A header is the declaration surface of a C-family unit;
/// a definition in an implementation file is not itself an export.
#[test]
fn c_family_visibility_follows_the_header_and_explicit_markers() {
    let header = extract_file("api.h", "struct Api { int x; };\n");
    assert!(
        header
            .symbols
            .iter()
            .filter(|symbol| symbol.kind != SymbolKind::File)
            .all(|symbol| symbol.is_exported),
        "everything declared in a header is public API"
    );

    let implementation = extract_file(
        "api.c",
        concat!(
            "int ordinary(int a){return a;}\n",
            "static int internal(int a){return a;}\n",
            "extern \"C\" int ffi(int a){return a;}\n",
            "__attribute__((visibility(\"default\"))) int shared(int a){return a;}\n",
        ),
    );
    let exported = |name: &str| {
        implementation
            .symbols
            .iter()
            .find(|symbol| symbol.name == name)
            .unwrap_or_else(|| panic!("{name} must be extracted"))
            .is_exported
    };
    assert!(
        !exported("ordinary"),
        "a definition in an implementation file is not an export; the header publishes it"
    );
    assert!(!exported("internal"), "`static` has internal linkage");
    assert!(
        exported("ffi"),
        "`extern \"C\"` exists to be called from outside this corpus"
    );
    assert!(
        exported("shared"),
        "an explicit visibility attribute is direct evidence of an external interface"
    );
}

/// An attribute's contents are not calls.
///
/// `__attribute__((visibility("default")))` parses its argument list as a real
/// `call_expression`, so without a guard every such attribute emits a call to
/// `visibility` — a callee naming nothing in the program, the phantom-callee
/// class SC17 closed for JSX and Go.
#[test]
fn an_attribute_is_not_a_call() {
    let extraction = extract_file(
        "attr.c",
        concat!(
            "int helper(int);\n",
            "__attribute__((visibility(\"default\"))) int f(int a){ return helper(a); }\n",
        ),
    );
    // Asserted together so the test cannot pass merely because no call was
    // extracted at all, which is exactly what it would have done before the
    // family had any call extraction.
    assert!(
        callees(&extraction).contains(&"helper"),
        "the real call in the body must be extracted: {:?}",
        callees(&extraction)
    );
    assert!(
        !callees(&extraction).contains(&"visibility"),
        "an attribute's contents must never be recorded as a call: {:?}",
        callees(&extraction)
    );
}

/// A mention of an elaborated type is a use, not a declaration.
///
/// C spells `struct arena_chunk *prev` with the same node kind as
/// `struct arena_chunk { … }`; only the definition has a body. Emitting a symbol
/// for each mention gave `swift-cmark`'s `arena.c` **eight** `arena_chunk` nodes
/// for one struct and `cmark_node` nine across the corpus. Duplicate qualified
/// names are a broken join key, and they also made every reference to the type
/// ambiguous: fixing this recovered 841 real type-reference edges.
#[test]
fn an_elaborated_type_use_does_not_redeclare_the_type() {
    let extraction = extract_file(
        "arena.c",
        concat!(
            "struct chunk { int sz; struct chunk *prev; };\n",
            "static struct chunk *alloc(struct chunk *prev) {\n",
            "  struct chunk *c = 0;\n",
            "  return c;\n",
            "}\n",
            "enum kind { A };\n",
            "enum kind pick(enum kind k) { return k; }\n",
        ),
    );
    for type_name in ["chunk", "kind"] {
        let declared = extraction
            .symbols
            .iter()
            .filter(|symbol| symbol.name == type_name)
            .count();
        assert_eq!(
            declared, 1,
            "{type_name} is declared once and used many times; got {declared} symbols"
        );
    }
    // The invariant this protects, stated directly.
    let mut seen = HashSet::new();
    for symbol in &extraction.symbols {
        assert!(
            seen.insert(symbol.qualified_name.as_str()),
            "duplicate identity {:?} is a broken join key",
            symbol.qualified_name
        );
    }
}

/// A function-like macro with a block argument is not a function.
///
/// `PYBIND11_MODULE(NAME, m) { … }` and `TORCH_LIBRARY(ops, m) { … }` have a
/// function's shape and the grammar runs no preprocessor, so each parsed as a
/// `function_definition` and — once C-family visibility started meaning
/// something — each became a confident dead-code candidate for a function that
/// does not exist. The discriminator is the missing return type.
#[test]
fn a_function_like_macro_is_not_a_function_symbol() {
    let extraction = extract_file(
        "binding.cpp",
        concat!(
            "void real(int a);\n",
            "PYBIND11_MODULE(TORCH_EXTENSION_NAME, m) { m.def(\"forward\", &real); }\n",
            "int typed(int a) { return a; }\n",
        ),
    );
    let names = symbol_names(&extraction);
    assert!(
        !names.contains(&"binding.cpp::PYBIND11_MODULE"),
        "a macro invocation is not a function definition: {names:?}"
    );
    assert!(
        names.contains(&"binding.cpp::typed"),
        "a real definition with a return type is unaffected: {names:?}"
    );
    // Suppressing the symbol must also suppress the scope, or the calls inside
    // the macro body name a source symbol no node carries (SC9/SC10).
    let identities: HashSet<&str> = names.iter().copied().collect();
    for call in &extraction.calls {
        if let Some(caller) = call.caller_symbol.as_deref() {
            assert!(
                identities.contains(caller),
                "call to {:?} names source {caller:?}, which matches no symbol",
                call.callee_name
            );
        }
    }
}

/// A construct the grammar could not parse is not a function definition.
///
/// `.h` is ambiguous between C and C++ and routes to the C grammar, which has
/// no notion of a namespace, so `namespace at { … }` parses as a
/// `function_definition` with `namespace` as the return type and `at` as the
/// whole declarator. LibTorch declares `namespace at` in 2,486 of 3,028 sampled
/// headers; taking each as a function put 2,486 nodes named `at` into one
/// corpus, and a call to any name that large a candidate set covers then
/// materialises the resolver's full ambiguity cross-product. `struct TORCH_API
/// Foo { … }` misparses the same way, the macro standing where the grammar
/// expects a declarator.
///
/// The discriminator is the parameter list: every real definition declares one.
#[test]
fn a_construct_without_a_parameter_list_is_not_a_function() {
    let extraction = extract_file(
        "ops.h",
        concat!(
            "namespace at {\n",
            "namespace _ops {\n",
            "struct TORCH_API cumulative_trapezoid_x {\n",
            "  static constexpr const char* name = \"aten\";\n",
            "};\n",
            "}}\n",
            "int realFunction(int a);\n",
        ),
    );
    let names = symbol_names(&extraction);
    for misparsed in ["ops.h::at", "ops.h::_ops"] {
        assert!(
            !names.contains(&misparsed),
            "a namespace is not a function definition: {names:?}"
        );
    }
    // And the invariant that made this matter: one name, one node.
    let mut seen = HashSet::new();
    for symbol in &extraction.symbols {
        assert!(
            seen.insert(symbol.qualified_name.as_str()),
            "duplicate identity {:?}",
            symbol.qualified_name
        );
    }

    // The rule must not swallow real definitions, in either grammar.
    let real = extract_file(
        "real.cpp",
        "int withParams(int a) { return a; }\nint noArgs() { return 1; }\n",
    );
    for expected in ["real.cpp::withParams", "real.cpp::noArgs"] {
        assert!(
            symbol_names(&real).contains(&expected),
            "a real definition declares parameters, even an empty list: {:?}",
            symbol_names(&real)
        );
    }
}

/// A C++ constructor keeps its symbol even though it has no return type.
///
/// The macro rule above keys on the missing return type, and constructors,
/// destructors and conversion operators are the definitions that legitimately
/// lack one. This is the guard against that rule over-reaching.
#[test]
fn a_constructor_is_not_mistaken_for_a_macro() {
    let extraction = extract_file(
        "ctor.cpp",
        concat!(
            "struct S {\n",
            "  S() { init(); }\n",
            "  ~S() { teardown(); }\n",
            "  void init();\n",
            "  void teardown();\n",
            "};\n",
            "struct T { T(); };\n",
            "T::T() { setup(); }\n",
        ),
    );
    let names = symbol_names(&extraction);
    assert!(
        names.contains(&"ctor.cpp::S.S"),
        "an in-class constructor is a definition: {names:?}"
    );
    assert!(
        names.contains(&"ctor.cpp::T.T"),
        "an out-of-line constructor is a definition: {names:?}"
    );
}

/// Objective-C identity is the whole selector, on both sides of the call.
///
/// `-a:b:` and `-a:c:` are different methods, so the first selector part is not
/// an identity. The definition and the message expression are built by matching
/// rules precisely so the two join.
#[test]
fn objective_c_methods_are_identified_by_their_full_selector() {
    let extraction = extract_file(
        "sel.m",
        concat!(
            "@implementation Foo\n",
            "- (int)a:(int)x b:(int)y { return x; }\n",
            "- (int)run { return [self a:1 b:2]; }\n",
            "@end\n",
        ),
    );
    let names = symbol_names(&extraction);
    assert!(
        names.contains(&"sel.m::Foo.-a:b:"),
        "a keyword method is named by its sigil and whole selector: {names:?}"
    );
    assert!(
        names.contains(&"sel.m::Foo.-run"),
        "a zero-argument selector carries its sigil and no colon: {names:?}"
    );
    assert!(
        callees(&extraction).contains(&"a:b:"),
        "the message must name the same selector the definition carries: {:?}",
        callees(&extraction)
    );
    // `@interface Foo` and `@implementation Foo` are two halves of one class and
    // must not become two nodes carrying one name.
    let both = extract_file(
        "pair.m",
        "@interface Foo : NSObject\n- (int)run;\n@end\n@implementation Foo\n- (int)run { return 1; }\n@end\n",
    );
    assert_eq!(
        both.symbols
            .iter()
            .filter(|symbol| symbol.name == "Foo")
            .count(),
        1,
        "an interface and its implementation are one class: {:?}",
        symbol_names(&both)
    );
}

/// Entry points the runtime reaches without a call site stay live.
///
/// The dangerous direction of the visibility change is reporting reachable code
/// as dead. Each of these is invoked by name by something outside the corpus:
/// the C runtime, the CUDA host API, the Metal host API, the Objective-C
/// runtime, and libFuzzer's driver.
#[test]
fn runtime_entry_points_are_annotated() {
    for (path, source, symbol, expected) in [
        (
            "app.c",
            "int main(void){ return 0; }\n",
            "app.c::main",
            "Program entry point",
        ),
        (
            "k.cu",
            "__global__ void kern(int* o){ }\n",
            "k.cu::kern",
            "CUDA kernel launched by name from host code",
        ),
        (
            "fuzz.c",
            "int LLVMFuzzerTestOneInput(const char* d, long s){ return 0; }\n",
            "fuzz.c::LLVMFuzzerTestOneInput",
            "libFuzzer harness entry point",
        ),
        (
            "obj.m",
            "@implementation Foo\n- (int)run { return 1; }\n@end\n",
            "obj.m::Foo.-run",
            "Objective-C method reachable by runtime selector dispatch",
        ),
    ] {
        let extraction = extract_file(path, source);
        let annotation = extraction
            .wiring
            .iter()
            .find(|wiring| wiring.target_symbol == symbol)
            .unwrap_or_else(|| {
                panic!(
                    "{path}: {symbol} must carry an entry-point annotation; got {:?}",
                    extraction.wiring
                )
            });
        assert!(matches!(annotation.kind, WiringKind::RuntimeEntryPoint));
        assert_eq!(annotation.details, expected);
    }

    // A Metal shader qualifier keeps its own, more specific reason.
    let metal = extract_file("s.metal", "kernel void reduce(){ }\n");
    assert!(
        metal
            .wiring
            .iter()
            .any(|wiring| wiring.target_symbol == "s.metal::reduce"
                && matches!(wiring.kind, WiringKind::RuntimeEntryPoint)),
        "a Metal shader entry point must stay live: {:?}",
        metal.wiring
    );

    // An ordinary helper next to an entry point must NOT be annotated, or the
    // exemption would be worthless.
    let plain = extract_file("plain.c", "int helper(int a){ return a; }\n");
    assert!(
        plain.wiring.is_empty(),
        "an ordinary function is not an entry point: {:?}",
        plain.wiring
    );
    let device_only = extract_file("d.cu", "__device__ int helper(int a){ return a; }\n");
    assert!(
        device_only.wiring.is_empty(),
        "`__device__` is callable only from the GPU side, not launched by the host: {:?}",
        device_only.wiring
    );
}

/// A C-family header prototype is emitted as a first-class declaration symbol
/// (`is_declaration = true`) carrying the full declaration span, while forward
/// declarations in `.c` implementation files, function-pointer variables,
/// struct fields, parameters, and typedefs are not emitted as prototypes.
#[test]
fn a_prototype_does_not_become_a_second_symbol() {
    let header_src = "\
int publicApi(int x);
struct Api { int (*cb)(int); int x; };
typedef int (*fn_t)(int);
extern int (*global_fp)(int);
static inline int inlineHelper(int a);
static inline int inlineHelper(int a) { return a + 1; }
";
    let header = extract_file("api.h", header_src);
    let public_api = header
        .symbols
        .iter()
        .find(|s| s.qualified_name == "api.h::publicApi")
        .expect("header prototype must be emitted as a symbol");
    assert!(
        public_api.is_declaration,
        "header prototype must be flagged is_declaration=true"
    );
    assert_eq!(public_api.kind, SymbolKind::Function);
    assert_eq!(
        &header_src[public_api.span.start_byte..public_api.span.end_byte],
        "int publicApi(int x);",
        "single-declarator header prototype span must cover the full declaration"
    );

    let api_struct = header
        .symbols
        .iter()
        .find(|s| s.qualified_name == "api.h::Api")
        .expect("a type definition in a header is still a symbol");
    assert!(!api_struct.is_declaration);

    let names = symbol_names(&header);
    assert!(
        !names.contains(&"api.h::cb") && !names.contains(&"api.h::global_fp"),
        "function-pointer fields and variables must not be emitted as prototypes: {names:?}"
    );
    let inline_helpers: Vec<_> = header
        .symbols
        .iter()
        .filter(|s| s.qualified_name == "api.h::inlineHelper")
        .collect();
    assert_eq!(
        inline_helpers.len(),
        1,
        "same-file prototype + definition must deduplicate to the definition: {inline_helpers:?}"
    );
    assert!(!inline_helpers[0].is_declaration);

    // A forward prototype in a `.c` implementation file must NOT be emitted.
    let impl_file = extract_file("impl.c", "int forwardOnly(int x);\n");
    let impl_names = symbol_names(&impl_file);
    assert!(
        !impl_names.contains(&"impl.c::forwardOnly"),
        "a prototype in a .c file must not be emitted: {impl_names:?}"
    );
}

/// A function-like macro is a callable; an object-like macro is a constant.
///
/// SC31 made this observable rather than creating it. Once C-family calls are
/// extracted, `ACTIONS(1)` is recorded as a call — and with no symbol behind
/// the `#define`, the graph held a call whose target it had never emitted.
/// Measured on this repository: **13,630** rows entered the defect tier from
/// that asymmetry alone, 7,372 of them `ACTIONS` inside a single generated
/// `parser.c` dispatch table, drowning the signal SC18/SC30 built the tier to
/// carry.
///
/// Both directions are pinned. Emitting *every* `#define` would add a node per
/// object-like constant for no resolution benefit, so `preproc_def` must stay
/// out — and a test that only asserted the positive would pass just as well
/// against a rule that emitted both.
#[test]
fn a_function_like_macro_is_a_symbol_and_an_object_like_macro_is_not() {
    let extraction = extract_file(
        "m.c",
        "#define ACTIONS(id) (id)\n#define MAXLEN 10\n\
         static int table[] = { ACTIONS(1), ACTIONS(2) };\n\
         int use(void) { return table[0] + MAXLEN; }\n",
    );
    let names = symbol_names(&extraction);
    assert!(
        names.contains(&"m.c::ACTIONS"),
        "a function-like macro is the target of a recorded call, so it must be a symbol: {names:?}"
    );
    assert!(
        !names.contains(&"m.c::MAXLEN"),
        "an object-like macro is a constant, never a callee: {names:?}"
    );
    assert!(
        callees(&extraction).contains(&"ACTIONS"),
        "the call this symbol exists to join must still be recorded: {:?}",
        callees(&extraction)
    );
}

/// A C function written between `@implementation` and `@end` is still a C
/// function: it belongs to no class, and C code can call it by its bare name.
/// Only a `- (...)` / `+ (...)` definition is a method of the class. A C++
/// in-class definition, by contrast, is a member and stays a method.
#[test]
fn a_c_function_inside_an_objc_implementation_is_a_free_function() {
    let extraction = extract_file(
        "o/T.m",
        "@implementation T\nint bar(void){ return 1; }\n- (int)x{ return bar(); }\n@end\n",
    );
    let kind_of = |qualified: &str| {
        extraction
            .symbols
            .iter()
            .find(|symbol| symbol.qualified_name == qualified)
            .map(|symbol| symbol.kind)
    };
    assert_eq!(
        kind_of("o/T.m::bar"),
        Some(SymbolKind::Function),
        "the C function is unqualified: {:?}",
        symbol_names(&extraction)
    );
    assert_eq!(
        kind_of("o/T.m::T.-x"),
        Some(SymbolKind::Method),
        "the ObjC method keeps its class: {:?}",
        symbol_names(&extraction)
    );
    assert_eq!(kind_of("o/T.m::T.bar"), None, "no method named bar");

    let cpp = extract_file("w.cpp", "struct W { friend int f(W) { return 1; } };\n");
    assert!(
        cpp.symbols
            .iter()
            .any(|symbol| symbol.kind == SymbolKind::Method),
        "an in-class C++ definition stays a member: {:?}",
        symbol_names(&cpp)
    );
}

fn assert_unique_single_colon_ids(extraction: &Extraction) {
    let mut seen = HashSet::new();
    for sym in &extraction.symbols {
        assert!(
            seen.insert(sym.qualified_name.as_str()),
            "{}: duplicate qualified_name {:?}",
            extraction.file_path,
            sym.qualified_name
        );
        assert!(
            sym.qualified_name.matches("::").count() <= 1,
            "{}: nested `::` in {:?}",
            extraction.file_path,
            sym.qualified_name
        );
    }
    for call in &extraction.calls {
        if let Some(caller) = call.caller_symbol.as_deref() {
            assert!(
                seen.contains(caller),
                "{}: call to {:?} has orphaned caller_symbol {:?}; symbols: {:?}",
                extraction.file_path,
                call.callee_name,
                caller,
                seen
            );
        }
    }
}

/// Reduced `mlx/event.h` and `mlx/dtype.h` C++ headers named `.h` re-parse as
/// `cpp` and yield the exact same relative symbol set as identical text named `.hpp`.
#[test]
fn cpp_dot_h_headers_reparse_as_cpp_matching_hpp() {
    let event_h = r#"
#pragma once
#include <cstdint>
#include "mlx/error.h"
namespace mlx::core {
using EventId = uint64_t;
class Event {
 public:
  Event() {}
  void wait();
  void set_error(Error& err) { error().store(&err); }
  bool valid() const { return event_ != nullptr; }
 private:
  void* event_ = nullptr;
};
}
"#;
    let dtype_h = r#"
#pragma once
#include <cstdint>
namespace mlx::core {
struct Dtype {
  enum class Val { bool_, float32, float64 };
  enum class Kind { b, f };
  constexpr explicit Dtype(Val val, uint8_t size) : val_(val), size_(size) {}
  constexpr Val val() const { return val_; }
  constexpr uint8_t size() const { return size_; }
 private:
  Val val_;
  uint8_t size_;
};
using DtypeVal = Dtype::Val;
}
"#;

    for (base, src) in [("mlx/event", event_h), ("mlx/dtype", dtype_h)] {
        let h_path = format!("{base}.h");
        let hpp_path = format!("{base}.hpp");
        devmap_extract::treesitter::reset_file_parse_count();
        let h_ext = extract_file(&h_path, src);
        let parses = devmap_extract::treesitter::take_file_parse_count();
        let hpp_ext = extract_file(&hpp_path, src);

        assert_eq!(parses, 2, "{h_path}: expected 1 C parse + 1 C++ re-parse");
        assert_eq!(
            h_ext.language, "c",
            "{h_path}: cache container language stays c"
        );
        assert_eq!(
            h_ext.code_language(),
            "cpp",
            "{h_path}: code_language is cpp"
        );
        assert!(
            matches!(
                h_ext.engine,
                devmap_extract::model::ExtractionEngine::TreeSitter { ref grammar, .. }
                    if grammar == "cpp"
            ),
            "{h_path}: engine must stamp cpp grammar: {:?}",
            h_ext.engine
        );
        assert!(
            matches!(
                h_ext.parse_outcome,
                devmap_extract::model::ParseOutcome::Clean
            ),
            "{h_path}: expected Clean after C++ re-parse: {:?}",
            h_ext.parse_outcome
        );
        assert!(
            h_ext
                .diagnostics
                .iter()
                .any(|d| d.contains("re-parsed as cpp")),
            "{h_path}: expected re-parse diagnostic, got {:?}",
            h_ext.diagnostics
        );
        assert_unique_single_colon_ids(&h_ext);

        let normalize = |ext: &Extraction, prefix: &str| {
            let mut rows: Vec<(String, SymbolKind, String, bool)> = ext
                .symbols
                .iter()
                .filter(|s| s.kind != SymbolKind::File)
                .map(|s| {
                    (
                        s.name.clone(),
                        s.kind,
                        s.qualified_name
                            .strip_prefix(prefix)
                            .unwrap_or(&s.qualified_name)
                            .to_string(),
                        s.is_exported,
                    )
                })
                .collect();
            rows.sort_by(|a, b| a.2.cmp(&b.2));
            rows
        };
        assert_eq!(
            normalize(&h_ext, &h_path),
            normalize(&hpp_ext, &hpp_path),
            "{h_path} must emit identical symbols to {hpp_path}"
        );
    }
}

/// Plain C headers (including those with `#ifdef __cplusplus extern "C"`) perform
/// exactly 1 parse and never trigger a second `cpp` parse.
#[test]
fn plain_c_header_never_triggers_second_parse() {
    let plain_h = r#"
#ifndef API_H
#define API_H
#ifdef __cplusplus
extern "C" {
#endif
typedef struct Node {
  int value;
  struct Node* next;
} Node;
int api_run(Node* n);
#ifdef __cplusplus
}
#endif
#endif
"#;
    devmap_extract::treesitter::reset_file_parse_count();
    let ext = extract_file("include/api.h", plain_h);
    let parses = devmap_extract::treesitter::take_file_parse_count();
    assert_eq!(parses, 1, "plain C header must do 1 parse, not 2");
    assert_eq!(ext.code_language(), "c");
}

/// On a tie (`cpp_charged == c_charged`), the `.h` header keeps C and logs why.
/// On a deadline overrun during C++ re-parse, the file is NOT failed — it keeps
/// the C `Partial` parse and logs the deadline fallback.
#[test]
fn cpp_header_tie_and_deadline_fallback_keep_c() {
    // `nullptr` is a positive C++ marker (valid identifier in C too, 0 errors
    // in either), while the invalid token sequence inside the body charges the
    // exact same error bytes in both C and C++ -> tie MUST keep C.
    let tie_src = "int p = nullptr;\nint broken_decl foo bar baz;\n";
    let tie = extract_file("tie.h", tie_src);
    assert_eq!(tie.code_language(), "c", "tie or worse must keep C");
    assert!(
        tie.diagnostics
            .iter()
            .any(|d| d.contains("c header kept as c")),
        "tie must record diagnostic: {:?}",
        tie.diagnostics
    );

    // Forced deadline on the C++ re-parse must preserve the C `Partial` parse.
    let cpp_hdr = "namespace a { class Box { public: int f() { return 1; } }; }\n";
    devmap_extract::treesitter::set_force_c_header_reparse_deadline(true);
    let fallback = extract_file("deadline.h", cpp_hdr);
    devmap_extract::treesitter::set_force_c_header_reparse_deadline(false);

    assert_eq!(fallback.code_language(), "c", "deadline fallback keeps C");
    assert!(
        matches!(
            fallback.parse_outcome,
            devmap_extract::model::ParseOutcome::Partial { .. }
        ),
        "deadline fallback must keep C Partial (not Failed): {:?}",
        fallback.parse_outcome
    );
    assert!(
        fallback
            .diagnostics
            .iter()
            .any(|d| d.contains("parse deadline")),
        "deadline fallback must record diagnostic: {:?}",
        fallback.diagnostics
    );
}

/// Uppercase `.C` routes to C++ while lowercase `.c` stays C, and
/// `grammar_version_for("c")` / `grammar_version_for("objc")` include `tree-sitter-cpp`.
#[test]
fn uppercase_c_routes_to_cpp_and_grammar_identities_name_cpp() {
    assert_eq!(
        devmap_extract::detect_language(std::path::Path::new("src/unit.C")),
        "cpp"
    );
    assert_eq!(
        devmap_extract::detect_language(std::path::Path::new("src/unit.c")),
        "c"
    );
    let ext = extract_file(
        "src/unit.C",
        "class Box { public: int f() { return 1; } };\n",
    );
    assert_eq!(ext.language, "cpp");
    assert_eq!(ext.code_language(), "cpp");
    assert!(symbol_names(&ext).contains(&"src/unit.C::Box.f"));

    let c_id = devmap_extract::cache::grammar_version_for("c");
    assert!(
        c_id.contains("tree-sitter-cpp"),
        "grammar_version_for(\"c\") must name tree-sitter-cpp: {c_id}"
    );
    let objc_id = devmap_extract::cache::grammar_version_for("objc");
    assert!(
        objc_id.contains("tree-sitter-cpp"),
        "grammar_version_for(\"objc\") must name tree-sitter-cpp: {objc_id}"
    );
}

/// `typedef` and C++ `using` aliases emit `Struct` symbols without duplicating
/// same-named tagged structs or creating self-references.
#[test]
fn typedef_and_cpp_using_emit_struct_symbols_without_duplicates() {
    let c_ext = extract_file(
        "types.h",
        concat!(
            "typedef struct X { int a; } X;\n",
            "typedef struct { int b; } Foo;\n",
            "typedef int (*fn_t)(int);\n",
            "typedef int my_int;\n",
            "typedef int MultiA, *MultiB;\n",
        ),
    );
    assert_unique_single_colon_ids(&c_ext);
    let c_names = symbol_names(&c_ext);
    for expected in [
        "types.h::X",
        "types.h::Foo",
        "types.h::fn_t",
        "types.h::my_int",
        "types.h::MultiA",
        "types.h::MultiB",
    ] {
        assert!(
            c_names.contains(&expected),
            "missing typedef symbol {expected}: {c_names:?}"
        );
    }
    assert_eq!(
        c_ext.symbols.iter().filter(|s| s.name == "X").count(),
        1,
        "`typedef struct X {{...}} X;` must emit exactly one `X`"
    );

    let cpp_ext = extract_file(
        "aliases.hpp",
        concat!(
            "using TopAlias = int;\n",
            "using namespace std;\n",
            "namespace a { using Shared = int; }\n",
            "namespace b { using Shared = double; }\n",
            "using a::Shared;\n",
        ),
    );
    assert_unique_single_colon_ids(&cpp_ext);
    let cpp_names = symbol_names(&cpp_ext);
    for expected in [
        "aliases.hpp::TopAlias",
        "aliases.hpp::a.Shared",
        "aliases.hpp::b.Shared",
    ] {
        assert!(
            cpp_names.contains(&expected),
            "missing C++ using alias {expected}: {cpp_names:?}"
        );
    }
    assert!(
        !cpp_names.contains(&"aliases.hpp::std"),
        "`using namespace std;` must not emit a symbol: {cpp_names:?}"
    );
}

/// Sub-card 4: non-header `static` free functions populate `tu_private_statics`,
/// while headers (`static inline`) and C++ `static` class methods are excluded.
#[test]
fn tu_private_statics_records_only_non_header_static_free_functions() {
    let c_ext = extract_file(
        "unit.c",
        concat!(
            "static int priv_a(void) { return 1; }\n",
            "static inline int priv_b(void) { return 2; }\n",
            "int pub_fn(void) { static int local_counter = 0; return priv_a() + priv_b() + local_counter; }\n",
        ),
    );
    assert_eq!(
        c_ext.tu_private_statics,
        vec!["unit.c::priv_a".to_string(), "unit.c::priv_b".to_string(),]
    );

    let h_ext = extract_file(
        "unit.h",
        "static inline int hdr_helper(void) { return 1; }\nstatic int hdr_static(void) { return 2; }\n",
    );
    assert!(
        h_ext.tu_private_statics.is_empty(),
        "header statics must remain cross-file visible: {:?}",
        h_ext.tu_private_statics
    );

    let cpp_ext = extract_file(
        "unit.cpp",
        concat!(
            "struct S { static int class_static() { return 1; } };\n",
            "namespace ns { static int ns_priv() { return 2; } }\n",
            "static int top_priv() { return 3; }\n",
            "int top_pub() { return 4; }\n",
        ),
    );
    assert_eq!(
        cpp_ext.tu_private_statics,
        vec![
            "unit.cpp::ns.ns_priv".to_string(),
            "unit.cpp::top_priv".to_string(),
        ]
    );
}

/// Sub-card 6: C type-vs-callable collision, C++ namespaces, ObjC `-x`/`+x` &
/// categories, `#if` duplicate C functions inside `@implementation`, and ObjC++
/// `.mm` `struct W` inline & out-of-line `W::inl2` inside `@implementation`.
#[test]
fn c_family_id_collisions_and_objcpp_containers_stay_unique_and_accurate() {
    // (a) C `struct X` + `int X()` + non-colliding `struct Y`
    let c_coll = extract_file(
        "coll.c",
        "struct X { int a; };\nstruct Y { int b; };\nint X(void) { return 1; }\n",
    );
    assert_unique_single_colon_ids(&c_coll);
    let c_names = symbol_names(&c_coll);
    assert!(c_names.contains(&"coll.c::struct.X"), "{c_names:?}");
    assert!(c_names.contains(&"coll.c::X"), "{c_names:?}");
    assert!(
        c_names.contains(&"coll.c::Y"),
        "non-colliding struct keeps bare id: {c_names:?}"
    );

    // (b) C++ namespaces: free functions stay `Function` (NOT `Method`)
    let ns_ext = extract_file(
        "ns.cpp",
        concat!(
            "namespace a { int init() { return 1; } }\n",
            "namespace b { int init() { return 2; } }\n",
            "namespace a::inner { class Outer { struct W { int f() { return init(); } }; }; }\n",
        ),
    );
    assert_unique_single_colon_ids(&ns_ext);
    for id in ["ns.cpp::a.init", "ns.cpp::b.init"] {
        let sym = ns_ext
            .symbols
            .iter()
            .find(|s| s.qualified_name == id)
            .unwrap_or_else(|| panic!("missing {id}: {:?}", symbol_names(&ns_ext)));
        assert_eq!(sym.kind, SymbolKind::Function, "{id} must stay Function");
        assert_eq!(sym.name, "init");
        assert_eq!(sym.parent_symbol.as_deref(), Some("ns.cpp"));
    }
    let wf = ns_ext
        .symbols
        .iter()
        .find(|s| s.qualified_name == "ns.cpp::a.inner.Outer.W.f")
        .expect("nested C++ struct method");
    assert_eq!(wf.kind, SymbolKind::Method);
    assert_eq!(wf.parent_symbol.as_deref(), Some("ns.cpp::a.inner.Outer.W"));

    // (c) ObjC `-x` vs `+x` and categories
    let objc_ext = extract_file(
        "cls.m",
        concat!(
            "@implementation Foo\n",
            "- (int)x { return 1; }\n",
            "+ (int)x { return 2; }\n",
            "@end\n",
            "@implementation Foo (Cat1)\n",
            "- (int)catOne { return [self x]; }\n",
            "@end\n",
            "@implementation Foo (Cat2)\n",
            "- (int)catTwo { return [Foo x]; }\n",
            "@end\n",
        ),
    );
    assert_unique_single_colon_ids(&objc_ext);
    let objc_names = symbol_names(&objc_ext);
    for expected in [
        "cls.m::Foo",
        "cls.m::Foo.-x",
        "cls.m::Foo.+x",
        "cls.m::Foo(Cat1)",
        "cls.m::Foo(Cat2)",
        "cls.m::Foo.-catOne",
        "cls.m::Foo.-catTwo",
    ] {
        assert!(
            objc_names.contains(&expected),
            "missing {expected}: {objc_names:?}"
        );
    }
    for id in ["cls.m::Foo.-x", "cls.m::Foo.+x"] {
        let sym = objc_ext
            .symbols
            .iter()
            .find(|s| s.qualified_name == id)
            .unwrap();
        assert_eq!(sym.name, "x", "sym.name must stay bare selector");
        assert_eq!(sym.kind, SymbolKind::Method);
    }

    // (d) Two `@implementation` blocks with same-name C function `x` under `#if`
    let ifdef_m = extract_file(
        "ifdef.m",
        concat!(
            "#if TARGET_A\n",
            "@implementation T\n",
            "static int x(void) { return helper_a(); }\n",
            "@end\n",
            "#else\n",
            "@implementation T\n",
            "static int x(void) { return helper_b(); }\n",
            "@end\n",
            "#endif\n",
        ),
    );
    assert_unique_single_colon_ids(&ifdef_m);
    let xs: Vec<&str> = ifdef_m
        .symbols
        .iter()
        .filter(|s| s.name == "x" && s.kind == SymbolKind::Function)
        .map(|s| s.qualified_name.as_str())
        .collect();
    assert_eq!(xs.len(), 2, "both #if branches kept: {xs:?}");
    assert_eq!(xs[0], "ifdef.m::x");
    assert!(
        xs[1].starts_with("ifdef.m::x@"),
        "later #if copy gets @<start_byte>: {xs:?}"
    );
    assert_eq!(
        ifdef_m.tu_private_statics.len(),
        2,
        "both static #if copies retargeted in tu_private_statics: {:?}",
        ifdef_m.tu_private_statics
    );

    // (e) ObjC++ `.mm`: inline `struct W { int inl() {} };` and out-of-line
    // `int W::inl2() {}` inside `@implementation T` alongside plain C fn & ObjC method
    let mm_ext = extract_file(
        "objcpp.mm",
        concat!(
            "@implementation T\n",
            "struct W {\n",
            "  int inl() { return helper(); }\n",
            "};\n",
            "int W::inl2() { return helper(); }\n",
            "int plain_c(void) { return 3; }\n",
            "- (int)x { return plain_c(); }\n",
            "@end\n",
        ),
    );
    assert_unique_single_colon_ids(&mm_ext);
    let kind_of = |q: &str| {
        mm_ext
            .symbols
            .iter()
            .find(|s| s.qualified_name == q)
            .map(|s| s.kind)
    };
    assert_eq!(
        kind_of("objcpp.mm::W"),
        Some(SymbolKind::Struct),
        "{:?}",
        symbol_names(&mm_ext)
    );
    assert_eq!(
        kind_of("objcpp.mm::W.inl"),
        Some(SymbolKind::Method),
        "{:?}",
        symbol_names(&mm_ext)
    );
    assert_eq!(
        kind_of("objcpp.mm::W.inl2"),
        Some(SymbolKind::Method),
        "{:?}",
        symbol_names(&mm_ext)
    );
    assert_eq!(
        kind_of("objcpp.mm::plain_c"),
        Some(SymbolKind::Function),
        "{:?}",
        symbol_names(&mm_ext)
    );
    assert_eq!(
        kind_of("objcpp.mm::T.-x"),
        Some(SymbolKind::Method),
        "{:?}",
        symbol_names(&mm_ext)
    );
}

/// Regression #1 (`mlx/primitives.h` root-ERROR tie): comparing
/// `(charged_error_bytes, charged_error_region_count)` switches to C++ when
/// C++ strictly improves the score (fewer bytes, or equal bytes with fewer
/// charged error regions — also directly unit-tested in `cfamily::tests`),
/// while a genuine tie (equal bytes AND equal regions) still keeps C.
#[test]
fn c_header_reparse_breaks_root_error_byte_ties_by_region_count() {
    // Reduced `mlx/primitives.h` shape: C++ header with multi-line macro
    // definitions and namespace-scoped classes must re-parse as C++ and match
    // `.hpp` symbol extraction.
    let primitives_like = concat!(
        "#pragma once\n",
        "#define DEFINE_VMAP() \\\n",
        "  virtual int vmap() override;\n",
        "#define DEFINE_NAME(P) \\\n",
        "  const char* name() const override { return #P; }\n",
        "namespace mlx::core {\n",
        "class Primitive {\n",
        " public:\n",
        "  explicit Primitive(int s) : s_(s) {}\n",
        "  int stream() const { return s_; }\n",
        " private:\n",
        "  int s_;\n",
        "};\n",
        "class Abs : public Primitive {\n",
        " public:\n",
        "  explicit Abs(int s) : Primitive(s) {}\n",
        "  int eval() const { return stream(); }\n",
        "};\n",
        "} // namespace mlx::core\n",
    );
    let h_ext = extract_file("primitives.h", primitives_like);
    let hpp_ext = extract_file("primitives.hpp", primitives_like);
    assert_eq!(
        h_ext.code_language(),
        "cpp",
        "C++ header must re-parse as cpp; diagnostics={:?}",
        h_ext.diagnostics
    );
    assert!(
        h_ext
            .diagnostics
            .iter()
            .any(|d| d.contains("re-parsed as cpp")),
        "expected re-parse diagnostic: {:?}",
        h_ext.diagnostics
    );
    let h_names = symbol_names(&h_ext);
    let hpp_names: Vec<String> = symbol_names(&hpp_ext)
        .into_iter()
        .map(|s| s.replace("primitives.hpp", "primitives.h"))
        .collect();
    let h_names_owned: Vec<String> = h_names.iter().map(|s| (*s).to_string()).collect();
    assert_eq!(
        h_names_owned, hpp_names,
        "`.h` re-parse must match `.hpp` symbol set"
    );
    assert!(
        h_names.contains(&"primitives.h::mlx.core.Primitive"),
        "expected recovered C++ class Primitive: {h_names:?}"
    );
    assert!(
        h_names.contains(&"primitives.h::mlx.core.Abs"),
        "expected recovered C++ class Abs: {h_names:?}"
    );

    // Genuine tie: equal merged charged bytes AND equal charged error region
    // count must STILL keep C (diagnostic reports `(N (R) -> N (R))`).
    let genuine_tie = "int p = nullptr;\nint f(void) { return 1 + 2 3; }\n";
    let tie_ext = extract_file("genuine_tie.h", genuine_tie);
    assert_eq!(
        tie_ext.code_language(),
        "c",
        "genuine (bytes, regions) tie must keep C; diagnostics={:?}",
        tie_ext.diagnostics
    );
    let kept_diag = tie_ext
        .diagnostics
        .iter()
        .find(|d| d.contains("c header kept as c"))
        .unwrap_or_else(|| panic!("expected kept-as-c diagnostic: {:?}", tie_ext.diagnostics));
    let (_, after_open) = kept_diag
        .split_once("bytes/regions (")
        .unwrap_or_else(|| panic!("unexpected kept-as-c diagnostic format: {kept_diag}"));
    let inner = after_open
        .strip_suffix(')')
        .unwrap_or_else(|| panic!("unexpected kept-as-c diagnostic format: {kept_diag}"));
    let (lhs, rhs) = inner
        .split_once(" -> ")
        .unwrap_or_else(|| panic!("unexpected kept-as-c diagnostic format: {kept_diag}"));
    assert_eq!(
        lhs.trim(),
        rhs.trim(),
        "genuine tie fixture must have identical (bytes, regions) in C and C++: {kept_diag}"
    );
}

/// Regression #2 (`split_cfg_copies` scope gating for C-family):
/// - C++ function & method overloads in the same scope stay unified (NO `@<byte>` split).
/// - C forward-decl + definition pairs (`typedef struct TSLanguage TSLanguage;
///   struct TSLanguage { ... };`) stay unified (NO `@<byte>` split).
/// - `#if`/`#else` variants AND same-name C functions in distinct Objective-C
///   `@implementation` blocks STILL split onto distinct `@<byte>` IDs.
#[test]
fn c_family_cfg_copy_split_only_splits_across_preproc_or_objc_impl_scopes() {
    // (a) C++ class method overloads AND free function overloads stay unified.
    let overloads = extract_file(
        "array.cpp",
        concat!(
            "#ifndef ARRAY_H\n",
            "#define ARRAY_H\n",
            "class array {\n",
            " public:\n",
            "  void set_data(int x) { use_i(x); }\n",
            "  void set_data(float x) { use_f(x); }\n",
            "};\n",
            "int convert(int a) { return a; }\n",
            "double convert(double a) { return a; }\n",
            "#endif\n",
        ),
    );
    let set_data_ids: Vec<&str> = overloads
        .symbols
        .iter()
        .filter(|s| s.name == "set_data")
        .map(|s| s.qualified_name.as_str())
        .collect();
    assert!(
        !set_data_ids.is_empty()
            && set_data_ids
                .iter()
                .all(|id| *id == "array.cpp::array.set_data"),
        "C++ method overloads in same scope must stay unified (no @<byte> split): {set_data_ids:?}"
    );
    let convert_ids: Vec<&str> = overloads
        .symbols
        .iter()
        .filter(|s| s.name == "convert")
        .map(|s| s.qualified_name.as_str())
        .collect();
    assert!(
        !convert_ids.is_empty() && convert_ids.iter().all(|id| *id == "array.cpp::convert"),
        "C++ free overloads in same scope must stay unified (no @<byte> split): {convert_ids:?}"
    );

    // (b) C forward-decl + struct definition pair stays unified.
    let fwd_pair = extract_file(
        "api.h",
        concat!(
            "#ifndef API_H\n",
            "#define API_H\n",
            "typedef struct TSLanguage TSLanguage;\n",
            "struct TSLanguage { int x; };\n",
            "#endif\n",
        ),
    );
    let ts_ids: Vec<&str> = fwd_pair
        .symbols
        .iter()
        .filter(|s| s.name == "TSLanguage")
        .map(|s| s.qualified_name.as_str())
        .collect();
    assert!(
        !ts_ids.is_empty() && ts_ids.iter().all(|id| *id == "api.h::TSLanguage"),
        "C typedef forward-decl + struct definition must stay unified (no @<byte> split): {ts_ids:?}"
    );

    // (c1) `#if`/`#else` variants STILL split into distinct IDs.
    let if_else = extract_file(
        "branch.c",
        concat!(
            "#if USE_FAST\n",
            "int compute(int x) { return fast(x); }\n",
            "#else\n",
            "int compute(int x) { return slow(x); }\n",
            "#endif\n",
        ),
    );
    assert_unique_single_colon_ids(&if_else);
    let compute_ids: Vec<&str> = if_else
        .symbols
        .iter()
        .filter(|s| s.name == "compute")
        .map(|s| s.qualified_name.as_str())
        .collect();
    assert_eq!(
        compute_ids.len(),
        2,
        "both #if/#else branches kept: {compute_ids:?}"
    );
    assert_eq!(compute_ids[0], "branch.c::compute");
    assert!(
        compute_ids[1].starts_with("branch.c::compute@"),
        "#else branch must split onto @<byte>: {compute_ids:?}"
    );

    // (c2) Two separate Objective-C `@implementation` blocks (even without
    // `#if`) containing same-name C functions STILL split into distinct IDs.
    let two_impls = extract_file(
        "two_impls.m",
        concat!(
            "@implementation Alpha\n",
            "static int local_helper(void) { return helper_a(); }\n",
            "@end\n",
            "@implementation Beta\n",
            "static int local_helper(void) { return helper_b(); }\n",
            "@end\n",
        ),
    );
    assert_unique_single_colon_ids(&two_impls);
    let helper_ids: Vec<&str> = two_impls
        .symbols
        .iter()
        .filter(|s| s.name == "local_helper")
        .map(|s| s.qualified_name.as_str())
        .collect();
    assert_eq!(
        helper_ids.len(),
        2,
        "both @implementation C functions kept: {helper_ids:?}"
    );
    assert_eq!(helper_ids[0], "two_impls.m::local_helper");
    assert!(
        helper_ids[1].starts_with("two_impls.m::local_helper@"),
        "second @implementation C function must split onto @<byte>: {helper_ids:?}"
    );
    assert_eq!(
        two_impls.tu_private_statics.len(),
        2,
        "both split static copies tracked in tu_private_statics: {:?}",
        two_impls.tu_private_statics
    );
}

#[test]
fn cpp_using_and_namespace_scopes_extract_all_forms_and_round_trip() {
    let src = concat!(
        "using ext::trimx;\n",
        "using ::global_ns::helper;\n",
        "using namespace std;\n",
        "namespace alias = a::b;\n",
        "enum class Color { Red };\n",
        "using enum Color;\n",
        "namespace a {\n",
        "  inline namespace v1 {\n",
        "    int f() { return 1; }\n",
        "  }\n",
        "  namespace {\n",
        "    int secret() { return 2; }\n",
        "  }\n",
        "  namespace b {\n",
        "    using namespace inner;\n",
        "    int run() {\n",
        "      using local_ext::bar;\n",
        "      int x = bar();\n",
        "      int y = a::b::f();\n",
        "      int z = ::ext::trimx();\n",
        "      int w = ::top_fn();\n",
        "      return x + y + z + w;\n",
        "    }\n",
        "  }\n",
        "}\n",
    );
    let ext = extract_file("unit.cpp", src);
    assert!(
        ext.cpp_using_extracted,
        "C++ extraction must set cpp_using_extracted = true"
    );

    // Check extracted `using` facts (Declaration, Directive, NamespaceAlias; `using enum` skipped).
    assert!(
        ext.cpp_usings.iter().any(|u| {
            u.kind == CppUsingKind::Declaration
                && !u.leading_global
                && u.target_path == vec!["ext", "trimx"]
                && u.local_name.as_deref() == Some("trimx")
                && u.enclosing_namespace.is_empty()
        }),
        "missing `using ext::trimx;`: {:?}",
        ext.cpp_usings
    );
    assert!(
        ext.cpp_usings.iter().any(|u| {
            u.kind == CppUsingKind::Declaration
                && u.leading_global
                && u.target_path == vec!["global_ns", "helper"]
                && u.local_name.as_deref() == Some("helper")
        }),
        "missing `using ::global_ns::helper;`: {:?}",
        ext.cpp_usings
    );
    assert!(
        ext.cpp_usings.iter().any(|u| {
            u.kind == CppUsingKind::Directive
                && u.target_path == vec!["std"]
                && u.local_name.is_none()
        }),
        "missing `using namespace std;`: {:?}",
        ext.cpp_usings
    );
    assert!(
        ext.cpp_usings.iter().any(|u| {
            u.kind == CppUsingKind::NamespaceAlias
                && u.local_name.as_deref() == Some("alias")
                && u.target_path == vec!["a", "b"]
        }),
        "missing `namespace alias = a::b;`: {:?}",
        ext.cpp_usings
    );
    assert!(
        !ext.cpp_usings
            .iter()
            .any(|u| u.local_name.as_deref() == Some("Color")),
        "`using enum Color;` must not be emitted as a function/namespace using: {:?}",
        ext.cpp_usings
    );
    // Block-scoped `using local_ext::bar;` keeps enclosing namespace `["a", "b"]`
    // and a narrower scope span than the whole file.
    let block_u = ext
        .cpp_usings
        .iter()
        .find(|u| u.local_name.as_deref() == Some("bar"))
        .expect("block-scoped `using local_ext::bar;`");
    assert_eq!(block_u.enclosing_namespace, vec!["a", "b"]);
    assert!(block_u.scope_span.end_byte - block_u.scope_span.start_byte < src.len());

    // Check extracted namespace scopes (outer `a`, inline `a::v1`, anonymous `a::anon`, nested `a::b`).
    assert!(
        ext.cpp_namespace_scopes
            .iter()
            .any(|ns| ns.path == vec!["a", "v1"] && ns.is_inline && !ns.is_anonymous),
        "inline namespace a::v1 must be recorded: {:?}",
        ext.cpp_namespace_scopes
    );
    assert!(
        ext.cpp_namespace_scopes
            .iter()
            .any(|ns| ns.path == vec!["a", "anon"] && ns.is_anonymous),
        "anonymous namespace inside a must be recorded: {:?}",
        ext.cpp_namespace_scopes
    );
    assert!(
        ext.cpp_namespace_scopes
            .iter()
            .any(|ns| ns.path == vec!["a", "b"] && !ns.is_anonymous),
        "nested namespace a::b must be recorded: {:?}",
        ext.cpp_namespace_scopes
    );

    // Qualified calls must preserve their full qualifier path (never stripped to bare or inner segment).
    let receiver_of = |callee: &str| -> Option<String> {
        ext.calls
            .iter()
            .find(|c| c.callee_name == callee)
            .and_then(|c| c.receiver_expr.clone())
    };
    assert_eq!(receiver_of("f").as_deref(), Some("a::b"));
    assert_eq!(receiver_of("trimx").as_deref(), Some("::ext"));
    assert_eq!(receiver_of("top_fn").as_deref(), Some("::"));

    // Durable store JSON round-trip preserves `cpp_usings`, `cpp_namespace_scopes`, and `cpp_using_extracted`.
    let durable = ext.for_durable_store();
    let json = serde_json::to_string(&durable).expect("serialize durable extraction");
    let reloaded: Extraction = serde_json::from_str(&json).expect("deserialize durable extraction");
    assert_eq!(reloaded.cpp_usings, ext.cpp_usings);
    assert_eq!(reloaded.cpp_namespace_scopes, ext.cpp_namespace_scopes);
    assert!(reloaded.cpp_using_extracted);

    // Plain C files must keep `cpp_using_extracted == false`.
    let c_ext = extract_file("plain.c", "int f(void) { return 1; }\n");
    assert!(!c_ext.cpp_using_extracted);
    assert!(c_ext.cpp_usings.is_empty());
}

/// C Regression #1 (#60/#61): same-file `struct X { ... }; typedef struct X X;`
/// and forward `typedef struct X X; struct X { ... };` (plus cross-file opaque
/// `typedef struct curl_mime curl_mime;` beside `struct curl_mime { ... };`)
/// must emit exactly 1 `Struct` node per type rather than duplicate twins that
/// break `UniqueGlobal` resolution.
#[test]
fn c_struct_and_self_typedef_emit_single_struct_node() {
    // (a) `struct CURLMsg { ... }; typedef struct CURLMsg CURLMsg;` -> 1 Struct node.
    let multi_h = extract_file(
        "include/curl/multi.h",
        concat!(
            "struct CURLMsg { int x; };\n",
            "typedef struct CURLMsg CURLMsg;\n",
        ),
    );
    let curl_msg: Vec<_> = multi_h
        .symbols
        .iter()
        .filter(|s| s.name == "CURLMsg")
        .collect();
    assert_eq!(
        curl_msg.len(),
        1,
        "struct + self-typedef must emit 1 Struct node: {curl_msg:?}"
    );
    assert_eq!(curl_msg[0].kind, SymbolKind::Struct);

    // (b) Forward `typedef struct Foo Foo; struct Foo { ... };` -> 1 Struct node.
    let fwd_h = extract_file(
        "zstd_compress_internal.h",
        concat!("typedef struct Foo Foo;\n", "struct Foo { int x; };\n",),
    );
    let foo: Vec<_> = fwd_h.symbols.iter().filter(|s| s.name == "Foo").collect();
    assert_eq!(
        foo.len(),
        1,
        "forward self-typedef + struct def must emit 1 Struct node: {foo:?}"
    );
    assert_eq!(foo[0].kind, SymbolKind::Struct);

    // (c) Cross-file opaque self-typedef (`typedef struct curl_mime curl_mime;`)
    //     does not shadow the real definition, while distinct aliases
    //     (`typedef struct Curl_URL CURLU;`) and anonymous structs still emit.
    let curl_h = extract_file(
        "include/curl/curl.h",
        concat!(
            "typedef struct curl_mime curl_mime;\n",
            "typedef struct Curl_URL CURLU;\n",
            "typedef struct { int a; } AnonStruct;\n",
        ),
    );
    assert_eq!(
        curl_h
            .symbols
            .iter()
            .filter(|s| s.name == "curl_mime")
            .count(),
        0,
        "forward opaque self-typedef must not emit duplicate Struct node"
    );
    assert_eq!(
        curl_h.symbols.iter().filter(|s| s.name == "CURLU").count(),
        1,
        "distinct typedef alias CURLU must still emit"
    );
    assert_eq!(
        curl_h
            .symbols
            .iter()
            .filter(|s| s.name == "AnonStruct")
            .count(),
        1,
        "anonymous typedef struct must still emit"
    );
}

/// `xxhash.h` regression: multiple `#if` / `#elif` / `#else` `typedef ... XXH32_hash_t`
/// branches colliding with a same-named `Function` in the same file must ALL move
/// to `typedef.XXH32_hash_t` (with later `#if` copies split to `@<byte>`) rather
/// than renaming only the first branch and leaving copies #2..N colliding with
/// the callable.
#[test]
fn c_ifdef_typedef_twins_colliding_with_callable_all_disambiguate_uniformly() {
    let src = concat!(
        "#if defined(A)\n",
        "typedef unsigned int XXH32_hash_t;\n",
        "#elif defined(B)\n",
        "typedef unsigned long XXH32_hash_t;\n",
        "#else\n",
        "typedef unsigned short XXH32_hash_t;\n",
        "#endif\n",
        "int XXH32_hash_t(int seed) { return seed; }\n",
    );
    let ext = extract_file("common/xxhash.h", src);
    let typedef_qnames: Vec<&str> = ext
        .symbols
        .iter()
        .filter(|s| s.name == "XXH32_hash_t" && s.kind == SymbolKind::Struct)
        .map(|s| s.qualified_name.as_str())
        .collect();
    assert_eq!(
        typedef_qnames.len(),
        3,
        "expected 3 #if typedef Struct nodes: {typedef_qnames:?}"
    );
    assert!(
        typedef_qnames[0] == "common/xxhash.h::typedef.XXH32_hash_t"
            && typedef_qnames[1..]
                .iter()
                .all(|q| q.starts_with("common/xxhash.h::typedef.XXH32_hash_t@")),
        "every #if typedef twin must disambiguate under typedef.XXH32_hash_t: {typedef_qnames:?}"
    );
    assert!(
        ext.symbols
            .iter()
            .any(|s| s.qualified_name == "common/xxhash.h::XXH32_hash_t"
                && s.kind == SymbolKind::Function),
        "callable keeps its bare qualified_name"
    );
}
