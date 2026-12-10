#![cfg(feature = "parse")]
//! S2. The bare-name rung answers only when nothing else is known about the
//! name: no import of it, no builtin or host global of that spelling, no
//! enclosing parameter or closure parameter, no visibility that hides the
//! declaration from the caller. Each case pairs a call that the rung used to
//! bind to a same-spelled repository declaration with the evidence that says
//! what it really is.

use devmap_extract::extract_file;
use devmap_extract::model::EdgeKind;
use devmap_resolve::model::{Resolution, ResolutionResult, UnresolvedClass, UnresolvedReference};
use devmap_resolve::Resolver;

fn resolve(files: &[(&str, &str)]) -> ResolutionResult {
    let extractions: Vec<_> = files
        .iter()
        .map(|(path, source)| extract_file(path, source))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    resolver.resolve_all(&extractions).unwrap()
}

fn call_edges_to<'a>(result: &'a ResolutionResult, target_suffix: &str) -> Vec<&'a str> {
    result
        .edges
        .iter()
        .filter(|edge| {
            edge.edge_kind == EdgeKind::Calls && edge.target_symbol.ends_with(target_suffix)
        })
        .map(|edge| edge.source_symbol.as_str())
        .collect()
}

fn row<'a>(result: &'a ResolutionResult, callee: &str) -> &'a UnresolvedReference {
    result
        .unresolved
        .iter()
        .find(|row| row.callee_name == callee)
        .unwrap_or_else(|| panic!("no ledger row for {callee}: {:?}", result.unresolved))
}

#[test]
fn a_package_import_is_external_not_a_repository_namesake() {
    let result = resolve(&[
        (
            "apps/web/src/v/npmcollide.ts",
            "import { formatTitle } from 'some-npm-lib';\nexport function callsNpm(): string { return formatTitle('y'); }\n",
        ),
        (
            "apps/web/src/lib/format.ts",
            "export function formatTitle(s: string): string { return s; }\n",
        ),
    ]);
    assert!(
        call_edges_to(&result, "::formatTitle").is_empty(),
        "an npm import must not bind to the repository's formatTitle"
    );
    assert!(
        matches!(&row(&result, "formatTitle").class, UnresolvedClass::External { module } if module == "some-npm-lib"),
        "{:?}",
        row(&result, "formatTitle").class
    );
}

#[test]
fn an_unindexed_relative_import_is_an_index_gap_never_a_global_bind() {
    let result = resolve(&[
        (
            "src/user.ts",
            "import { exportedArrow } from './gone.js';\nexport function useArrow() { return exportedArrow(); }\n",
        ),
        (
            "src/arrows.ts",
            "export const exportedArrow = () => 1;\nexport function exportedFn() { return 2; }\n",
        ),
    ]);
    assert!(call_edges_to(&result, "::exportedArrow").is_empty());
    assert_eq!(
        row(&result, "exportedArrow").class,
        UnresolvedClass::Unresolved
    );
}

/// The same import with a specifier that does name an indexed file — a TypeScript
/// ESM `.js` specifier for the `.ts` source — is proven by the import, so the
/// edge is the right one and not a namesake bind. (This test named the
/// specifier `./arrows.js` as an index gap before the TypeScript lane taught
/// import resolution the `.js` -> `.ts` mapping.)
#[test]
fn a_js_specifier_for_an_indexed_ts_file_binds_through_the_import() {
    let result = resolve(&[
        (
            "src/user.ts",
            "import { exportedArrow } from './arrows.js';\nexport function useArrow() { return exportedArrow(); }\n",
        ),
        (
            "src/arrows.ts",
            "export const exportedArrow = () => 1;\nexport function exportedFn() { return 2; }\n",
        ),
    ]);
    assert!(!call_edges_to(&result, "::exportedArrow").is_empty());
}

#[test]
fn a_family_builtin_is_not_bound_to_a_repository_function_of_that_name() {
    let result = resolve(&[
        ("app.py", "def run(xs):\n    return len(xs)\n"),
        ("helpers.py", "def len(xs):\n    return 0\n"),
    ]);
    assert!(call_edges_to(&result, "::len").is_empty());
    assert_eq!(row(&result, "len").class, UnresolvedClass::Builtin);
}

#[test]
fn a_swift_private_declaration_is_invisible_to_another_file() {
    let result = resolve(&[
        (
            "Sources/M/A.swift",
            "private func forwardSpan() -> Int { 1 }\nfunc keep() -> Int { forwardSpan() }\n",
        ),
        ("Sources/M/B.swift", "func use() -> Int { forwardSpan() }\n"),
    ]);
    let callers = call_edges_to(&result, "::forwardSpan");
    assert!(
        callers
            .iter()
            .all(|caller| caller.starts_with("Sources/M/A.swift")),
        "only the declaring file may call its private function: {callers:?}"
    );
}

#[test]
fn a_ts_module_binding_that_is_not_exported_is_invisible_to_another_file() {
    let result = resolve(&[
        (
            "a.ts",
            "function hidden(): number { return 1; }\nexport function shown(): number { return hidden(); }\n",
        ),
        ("b.ts", "export function use(): number { return hidden(); }\n"),
    ]);
    let callers = call_edges_to(&result, "::hidden");
    assert!(
        callers.iter().all(|caller| caller.starts_with("a.ts")),
        "a non-exported binding is private to its module: {callers:?}"
    );
}

#[test]
fn a_rust_item_that_is_not_pub_is_invisible_to_another_crate() {
    let result = resolve(&[
        (
            "a/src/lib.rs",
            "fn secret() -> i32 { 1 }\npub fn open_api() -> i32 { 2 }\n",
        ),
        (
            "b/src/lib.rs",
            "pub fn go() -> i32 {\n    secret() + open_api()\n}\n",
        ),
    ]);
    assert!(
        call_edges_to(&result, "::secret").is_empty(),
        "a private item of another crate cannot be named"
    );
    assert_eq!(
        call_edges_to(&result, "::open_api"),
        ["b/src/lib.rs::go"],
        "a pub item of another crate still binds"
    );
}

#[test]
fn a_swift_parameter_and_a_closure_parameter_shadow_a_project_function() {
    let result = resolve(&[
        (
            "Sources/M/A.swift",
            "func run(completion: () -> Void) { completion() }\nfunc each(_ xs: [Int]) { xs.forEach { handler in handler() } }\n",
        ),
        ("Sources/M/B.swift", "func completion() {}\nfunc handler() {}\n"),
    ]);
    assert!(call_edges_to(&result, "::completion").is_empty());
    assert!(call_edges_to(&result, "::handler").is_empty());
}

#[test]
fn a_kotlin_function_typed_parameter_shadows_a_project_method() {
    let result = resolve(&[(
        "gaps/Events.kt",
        "class Widget {\n    fun onStart(n: Int) {}\n}\n\nfun runWith(onStart: (Int) -> Unit) {\n    onStart(1)\n}\n",
    )]);
    assert!(call_edges_to(&result, "Widget.onStart").is_empty());
}

#[test]
fn a_kotlin_method_is_not_a_bare_callee_outside_every_type() {
    let result = resolve(&[
        (
            "gaps/Prefs.kt",
            "class Prefs {\n    fun putBoolean(key: String, value: Boolean) {}\n}\n",
        ),
        (
            "gaps/Save.kt",
            "fun save(editor: Editor) {\n    editor.apply { putBoolean(\"k\", true) }\n}\n",
        ),
    ]);
    assert!(
        call_edges_to(&result, "Prefs.putBoolean").is_empty(),
        "a top-level function has no implicit receiver to dispatch a method on"
    );
}

#[test]
fn an_unambiguous_bare_name_with_no_other_evidence_still_binds() {
    let result = resolve(&[
        ("a.js", "function only_one() {\n    return 1;\n}\n"),
        ("b.js", "function run() {\n    return only_one();\n}\n"),
    ]);
    let edge = result
        .edges
        .iter()
        .find(|edge| edge.edge_kind == EdgeKind::Calls && edge.source_symbol == "b.js::run")
        .expect("the unique bare name binds");
    assert!(matches!(
        edge.resolution.as_deref(),
        Some(Resolution::UniqueGlobal { .. })
    ));
}

#[test]
fn an_external_supertype_blocks_unique_global_for_kotlin_bare_calls() {
    let result = resolve(&[
        (
            "app/src/main/kotlin/gaps/Svc.kt",
            "package gaps\nimport android.app.Service\nclass PollService : Service() {\n    fun label(): String = getString(1)\n}\n",
        ),
        (
            "app/src/main/kotlin/other/Strings.kt",
            "package other\nfun getString(i: Int): String = i.toString()\n",
        ),
    ]);
    assert!(
        call_edges_to(&result, "::getString").is_empty(),
        "an inherited external supertype method must not bind to an unrelated top-level namesake: {:?}",
        result.edges
    );
    assert_eq!(row(&result, "getString").class, UnresolvedClass::Unresolved);
}

#[test]
fn an_external_supertype_blocks_unique_global_for_swift_bare_calls() {
    let result = resolve(&[
        (
            "Sources/App/View.swift",
            "import UIKit\nclass MyViewController : UIViewController {\n    func render() { layout() }\n}\n",
        ),
        (
            "Sources/Other/Layout.swift",
            "func layout() {}\n",
        ),
    ]);
    assert!(
        call_edges_to(&result, "::layout").is_empty(),
        "a swift external supertype method must not bind to an in-repo namesake: {:?}",
        result.edges
    );
}

#[test]
fn an_external_supertype_blocks_unique_global_for_java_bare_calls() {
    let result = resolve(&[
        (
            "src/com/example/MyServlet.java",
            "package com.example;\npublic class MyServlet extends HttpServlet {\n    public void handle() { initParam(); }\n}\n",
        ),
        (
            "src/other/Util.java",
            "package other;\npublic class Util {\n    public static void initParam() {}\n}\n",
        ),
    ]);
    assert!(
        call_edges_to(&result, "::initParam").is_empty(),
        "a java external supertype method must not bind to an in-repo namesake: {:?}",
        result.edges
    );
}

#[test]
fn a_deep_inheritance_chain_to_external_supertype_blocks_unique_global() {
    let result = resolve(&[
        (
            "src/pkg/Chain.kt",
            "package pkg\n\
             open class Base : ExternalSdkBase()\n\
             open class Mid : Base()\n\
             class Child : Mid() {\n\
                 fun test() { sdkMethod() }\n\
             }\n",
        ),
        ("src/other/Lib.kt", "package other\nfun sdkMethod() {}\n"),
    ]);
    assert!(
        call_edges_to(&result, "::sdkMethod").is_empty(),
        "a deep inheritance chain reaching an external supertype must block UniqueGlobal: {:?}",
        result.edges
    );
}

#[test]
fn languages_without_implicit_this_are_unaffected_by_external_supertype() {
    let result = resolve(&[
        (
            "app.js",
            "class MyHandler extends ExternalBase {\n    run() {\n        return unique_helper();\n    }\n}\n",
        ),
        ("lib.js", "function unique_helper() {\n    return 42;\n}\n"),
    ]);
    let callers = call_edges_to(&result, "::unique_helper");
    assert_eq!(
        callers,
        ["app.js::MyHandler.run"],
        "JS classic-script bare calls are not implicit this and bind via UniqueGlobal"
    );
}

#[test]
fn unimported_python_bare_call_abstains_instead_of_binding_unique_global() {
    let result = resolve(&[
        ("a.py", "def only_one():\n    return 1\n"),
        ("b.py", "def run():\n    return only_one()\n"),
    ]);
    assert!(
        call_edges_to(&result, "::only_one").is_empty(),
        "unimported Python bare calls must not bind cross-file via UniqueGlobal: {:?}",
        result.edges
    );
    assert_eq!(row(&result, "only_one").class, UnresolvedClass::Unresolved);

    // Positive controls: same-file and imported Python calls still bind.
    let imported = resolve(&[
        ("a.py", "def only_one():\n    return 1\n"),
        (
            "b.py",
            "from a import only_one\ndef local_fn():\n    return 2\ndef run():\n    return only_one() + local_fn()\n",
        ),
    ]);
    assert_eq!(call_edges_to(&imported, "::only_one"), ["b.py::run"]);
    assert_eq!(call_edges_to(&imported, "::local_fn"), ["b.py::run"]);
}

#[test]
fn unimported_python_bare_reference_abstains_instead_of_binding_unique_global() {
    let result = resolve(&[
        ("models.py", "class UniqueWidget:\n    pass\n"),
        (
            "consumer.py",
            "def take(w: UniqueWidget) -> UniqueWidget:\n    return w\n\nclass Sub(UniqueWidget):\n    pass\n",
        ),
    ]);
    let cross_file_refs: Vec<_> = result
        .edges
        .iter()
        .filter(|edge| {
            edge.source_file == "consumer.py" && edge.target_symbol == "models.py::UniqueWidget"
        })
        .collect();
    assert!(
        cross_file_refs.is_empty(),
        "unimported Python bare references must not bind cross-file via UniqueGlobal: {cross_file_refs:?}"
    );

    // Positive control: importing the class binds the references via ImportScoped.
    let imported = resolve(&[
        ("models.py", "class UniqueWidget:\n    pass\n"),
        (
            "consumer.py",
            "from models import UniqueWidget\ndef take(w: UniqueWidget) -> UniqueWidget:\n    return w\n",
        ),
    ]);
    assert!(
        imported.edges.iter().any(|edge| {
            edge.source_file == "consumer.py"
                && edge.target_symbol == "models.py::UniqueWidget"
                && matches!(
                    edge.resolution.as_deref(),
                    Some(Resolution::ImportScoped { .. })
                )
        }),
        "imported Python type reference must still resolve via ImportScoped: {:?}",
        imported.edges
    );
}

#[test]
fn local_variable_in_enclosing_scope_blocks_unique_global() {
    // Even in a language where UniqueGlobal is active (classic JS scripts),
    // a parameter or local variable declared in the enclosing scope must
    // block UniqueGlobal via bare_name_has_other_evidence.
    let js = resolve(&[
        ("lib.js", "function callback() {\n    return 1;\n}\n"),
        (
            "app.js",
            "function run(callback) {\n    return callback();\n}\n",
        ),
    ]);
    assert!(
        call_edges_to(&js, "::callback").is_empty(),
        "local parameter must not bind to a global namesake: {:?}",
        js.edges
    );
    assert_eq!(row(&js, "callback").class, UnresolvedClass::LocalBinding);

    // Same for Python local variables / parameters.
    let py = resolve(&[
        ("lib.py", "def callback():\n    return 1\n"),
        ("app.py", "def run(callback):\n    return callback()\n"),
    ]);
    assert!(
        call_edges_to(&py, "::callback").is_empty(),
        "Python local parameter must not bind to a global namesake: {:?}",
        py.edges
    );
    assert_eq!(row(&py, "callback").class, UnresolvedClass::LocalBinding);
}
