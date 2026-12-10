//! Virtual dispatch, cross-file field typing, and dotted receiver chains for
//! Java, C#, C++, PHP, and Ruby.

use devmap_extract::extract_file;
use devmap_extract::model::{EdgeKind, Extraction};
use devmap_resolve::model::{Resolution, ResolutionResult};
use devmap_resolve::Resolver;

fn resolve_files(files: &[(&str, &str)]) -> ResolutionResult {
    let extractions: Vec<Extraction> = files
        .iter()
        .map(|(path, src)| extract_file(path, src))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    resolver.resolve_all(&extractions).expect("resolve_all")
}

fn call_edges_from<'a>(
    res: &'a ResolutionResult,
    caller: &str,
) -> Vec<(&'a str, Option<&'a Resolution>)> {
    res.edges
        .iter()
        .filter(|e| e.edge_kind == EdgeKind::Calls && e.source_symbol == caller)
        .map(|e| (e.target_symbol.as_str(), e.resolution.as_deref()))
        .collect()
}

// ---------------------------------------------------------------------------
// 1. Virtual dispatch across Java, C#, C++, PHP, and Ruby + test-path filter
// ---------------------------------------------------------------------------

#[test]
fn java_interface_dispatch_and_test_exclusion() {
    let res = resolve_files(&[
        (
            "src/main/java/Engine.java",
            "public interface Engine { void tick(); }\n",
        ),
        (
            "src/main/java/FastEngine.java",
            "public class FastEngine implements Engine { public void tick() {} }\n",
        ),
        (
            "src/test/java/FakeEngineTest.java",
            "public class FakeEngineTest implements Engine { public void tick() {} }\n",
        ),
        (
            "src/main/java/Runner.java",
            "public class Runner { void run(Engine e) { e.tick(); } }\n",
        ),
        (
            "src/test/java/RunnerTest.java",
            "public class RunnerTest { void testRun(Engine e) { e.tick(); } }\n",
        ),
    ]);

    let prod = call_edges_from(&res, "src/main/java/Runner.java::Runner.run");
    assert!(
        prod.iter().any(|(dst, r)| {
            *dst == "src/main/java/Engine.java::Engine.tick"
                && matches!(r, Some(Resolution::ReceiverType { .. }))
        }),
        "Java production caller must emit direct ReceiverType edge: {prod:?}"
    );
    assert!(
        prod.iter().any(|(dst, r)| {
            *dst == "src/main/java/FastEngine.java::FastEngine.tick"
                && matches!(r, Some(Resolution::Dispatch { .. }))
        }),
        "Java production caller must emit Dispatch edge to FastEngine.tick: {prod:?}"
    );
    assert!(
        !prod.iter().any(|(dst, _)| dst.contains("FakeEngineTest")),
        "Java production caller must never dispatch to test-only subtype: {prod:?}"
    );

    let test = call_edges_from(&res, "src/test/java/RunnerTest.java::RunnerTest.testRun");
    assert!(
        test.iter().any(|(dst, r)| {
            *dst == "src/test/java/FakeEngineTest.java::FakeEngineTest.tick"
                && matches!(r, Some(Resolution::Dispatch { .. }))
        }),
        "Java test caller should dispatch to test subtype: {test:?}"
    );
}

#[test]
fn csharp_interface_dispatch_and_test_exclusion() {
    let res = resolve_files(&[
        ("src/IEngine.cs", "public interface IEngine { void Tick(); }\n"),
        (
            "src/FastEngine.cs",
            "public class FastEngine : IEngine { public void Tick() {} }\n",
        ),
        (
            "tests/FakeEngineTests.cs",
            "public class FakeEngineTests : IEngine { public void Tick() {} }\n",
        ),
        (
            "src/Runner.cs",
            "public class Runner { private IEngine engine; public void Run() { this.engine.Tick(); } }\n",
        ),
    ]);

    let prod = call_edges_from(&res, "src/Runner.cs::Runner.Run");
    assert!(
        prod.iter().any(|(dst, r)| {
            *dst == "src/IEngine.cs::IEngine.Tick"
                && matches!(r, Some(Resolution::ReceiverType { .. }))
        }),
        "C# production caller must emit direct ReceiverType edge: {prod:?}"
    );
    assert!(
        prod.iter().any(|(dst, r)| {
            *dst == "src/FastEngine.cs::FastEngine.Tick"
                && matches!(r, Some(Resolution::Dispatch { .. }))
        }),
        "C# production caller must emit Dispatch edge to FastEngine.Tick: {prod:?}"
    );
    assert!(
        !prod.iter().any(|(dst, _)| dst.contains("FakeEngineTests")),
        "C# production caller must never dispatch to test-only subtype: {prod:?}"
    );
}

#[test]
fn cpp_base_class_dispatch_and_test_exclusion() {
    let res = resolve_files(&[
        (
            "src/engine.hpp",
            "class Engine { public: virtual void tick() {} };\n",
        ),
        (
            "src/fast_engine.hpp",
            "class FastEngine : public Engine { public: void tick() override {} };\n",
        ),
        (
            "tests/fake_engine_test.hpp",
            "class FakeEngine : public Engine { public: void tick() override {} };\n",
        ),
        ("src/runner.cpp", "void run(Engine* e) { e->tick(); }\n"),
    ]);

    let prod = call_edges_from(&res, "src/runner.cpp::run");
    assert!(
        prod.iter().any(|(dst, r)| {
            *dst == "src/engine.hpp::Engine.tick"
                && matches!(r, Some(Resolution::ReceiverType { .. }))
        }),
        "C++ production caller must emit direct ReceiverType edge: {prod:?}"
    );
    assert!(
        prod.iter().any(|(dst, r)| {
            *dst == "src/fast_engine.hpp::FastEngine.tick"
                && matches!(r, Some(Resolution::Dispatch { .. }))
        }),
        "C++ production caller must emit Dispatch edge to FastEngine.tick: {prod:?}"
    );
    assert!(
        !prod.iter().any(|(dst, _)| dst.contains("FakeEngine")),
        "C++ production caller must never dispatch to test-only subtype: {prod:?}"
    );
}

#[test]
fn php_interface_dispatch_and_test_exclusion() {
    let res = resolve_files(&[
        (
            "src/Engine.php",
            "<?php class Engine { public function tick() {} }\n",
        ),
        (
            "src/FastEngine.php",
            "<?php class FastEngine extends Engine { public function tick() {} }\n",
        ),
        (
            "tests/FakeEngineTest.php",
            "<?php class FakeEngineTest extends Engine { public function tick() {} }\n",
        ),
        (
            "src/Runner.php",
            "<?php class Runner { public function run() { $e = new Engine(); $e->tick(); } }\n",
        ),
    ]);

    let prod = call_edges_from(&res, "src/Runner.php::Runner.run");
    assert!(
        prod.iter().any(|(dst, r)| {
            *dst == "src/Engine.php::Engine.tick"
                && matches!(r, Some(Resolution::ReceiverType { .. }))
        }),
        "PHP production caller must emit direct ReceiverType edge: {prod:?}"
    );
    assert!(
        prod.iter().any(|(dst, r)| {
            *dst == "src/FastEngine.php::FastEngine.tick"
                && matches!(r, Some(Resolution::Dispatch { .. }))
        }),
        "PHP production caller must emit Dispatch edge to FastEngine.tick: {prod:?}"
    );
    assert!(
        !prod.iter().any(|(dst, _)| dst.contains("FakeEngineTest")),
        "PHP production caller must never dispatch to test-only subtype: {prod:?}"
    );
}

#[test]
fn ruby_base_class_dispatch_and_test_exclusion() {
    let res = resolve_files(&[
        ("lib/engine.rb", "class Engine\n  def tick\n  end\nend\n"),
        (
            "lib/fast_engine.rb",
            "class FastEngine < Engine\n  def tick\n  end\nend\n",
        ),
        (
            "spec/fake_engine_spec.rb",
            "class FakeEngine < Engine\n  def tick\n  end\nend\n",
        ),
        (
            "lib/runner.rb",
            "class Runner\n  def run\n    e = Engine.new\n    e.tick\n  end\nend\n",
        ),
    ]);

    let prod = call_edges_from(&res, "lib/runner.rb::Runner.run");
    assert!(
        prod.iter().any(|(dst, r)| {
            *dst == "lib/engine.rb::Engine.tick"
                && matches!(r, Some(Resolution::ReceiverType { .. }))
        }),
        "Ruby production caller must emit direct ReceiverType edge: {prod:?}"
    );
    assert!(
        prod.iter().any(|(dst, r)| {
            *dst == "lib/fast_engine.rb::FastEngine.tick"
                && matches!(r, Some(Resolution::Dispatch { .. }))
        }),
        "Ruby production caller must emit Dispatch edge to FastEngine.tick: {prod:?}"
    );
    assert!(
        !prod.iter().any(|(dst, _)| dst.contains("FakeEngine")),
        "Ruby production caller must never dispatch to test-only subtype: {prod:?}"
    );
}

#[test]
fn java_dispatch_respects_fanout_cap() {
    let mut owned: Vec<(String, String)> = vec![
        (
            "src/Engine.java".into(),
            "public interface Engine { void tick(); }\n".into(),
        ),
        (
            "src/Runner.java".into(),
            "public class Runner { void run(Engine e) { e.tick(); } }\n".into(),
        ),
    ];
    for i in 0..17 {
        owned.push((
            format!("src/Impl{i}.java"),
            format!("public class Impl{i} implements Engine {{ public void tick() {{}} }}\n"),
        ));
    }
    let refs: Vec<(&str, &str)> = owned
        .iter()
        .map(|(p, s)| (p.as_str(), s.as_str()))
        .collect();
    let res = resolve_files(&refs);

    let prod = call_edges_from(&res, "src/Runner.java::Runner.run");
    assert!(
        prod.iter().any(|(dst, r)| {
            *dst == "src/Engine.java::Engine.tick"
                && matches!(r, Some(Resolution::ReceiverType { .. }))
        }),
        "Direct edge must be kept when fan-out exceeds cap: {prod:?}"
    );
    assert!(
        !prod
            .iter()
            .any(|(_, r)| matches!(r, Some(Resolution::Dispatch { .. }))),
        "Dispatch edges must not be emitted past DISPATCH_FANOUT_CAP: {prod:?}"
    );
    assert!(
        res.unresolved
            .iter()
            .any(|u| u.source_file == "src/Runner.java" && u.callee_name == "tick"),
        "One unresolved ledger row must be emitted when fan-out exceeds cap: {:?}",
        res.unresolved
    );
}

// ---------------------------------------------------------------------------
// 2. Cross-file fields & nested receiver chains (with virtual dispatch)
// ---------------------------------------------------------------------------

#[test]
fn java_cross_file_nested_field_chain_resolves_with_dispatch() {
    let res = resolve_files(&[
        (
            "src/Engine.java",
            "public interface Engine { void tick(); }\n",
        ),
        (
            "src/FastEngine.java",
            "public class FastEngine implements Engine { public void tick() {} }\n",
        ),
        (
            "src/Context.java",
            "public class Context { public Engine engine; }\n",
        ),
        (
            "src/Main.java",
            "public class Main { void run(Context ctx) { ctx.engine.tick(); } }\n",
        ),
    ]);

    let edges = call_edges_from(&res, "src/Main.java::Main.run");
    assert!(
        edges.iter().any(|(dst, r)| {
            *dst == "src/Engine.java::Engine.tick"
                && matches!(r, Some(Resolution::ReceiverType { .. }))
        }),
        "Java `ctx.engine.tick()` must resolve to Engine.tick across files: {edges:?}"
    );
    assert!(
        edges.iter().any(|(dst, r)| {
            *dst == "src/FastEngine.java::FastEngine.tick"
                && matches!(r, Some(Resolution::Dispatch { .. }))
        }),
        "Java `ctx.engine.tick()` must also dispatch to FastEngine.tick: {edges:?}"
    );
}

#[test]
fn csharp_cross_file_nested_field_chain_resolves_with_dispatch() {
    let res = resolve_files(&[
        ("src/IEngine.cs", "public interface IEngine { void Tick(); }\n"),
        (
            "src/FastEngine.cs",
            "public class FastEngine : IEngine { public void Tick() {} }\n",
        ),
        (
            "src/Context.cs",
            "public class Context { public IEngine engine; }\n",
        ),
        (
            "src/Main.cs",
            "public class Main { public void Run() { var ctx = new Context(); ctx.engine.Tick(); } }\n",
        ),
    ]);

    let edges = call_edges_from(&res, "src/Main.cs::Main.Run");
    assert!(
        edges.iter().any(|(dst, r)| {
            *dst == "src/IEngine.cs::IEngine.Tick"
                && matches!(r, Some(Resolution::ReceiverType { .. }))
        }),
        "C# `ctx.engine.Tick()` must resolve to IEngine.Tick across files: {edges:?}"
    );
    assert!(
        edges.iter().any(|(dst, r)| {
            *dst == "src/FastEngine.cs::FastEngine.Tick"
                && matches!(r, Some(Resolution::Dispatch { .. }))
        }),
        "C# `ctx.engine.Tick()` must also dispatch to FastEngine.Tick: {edges:?}"
    );
}

#[test]
fn cpp_cross_file_field_access_resolves() {
    let res = resolve_files(&[
        (
            "src/engine.hpp",
            "class Engine { public: virtual void tick() {} };\n",
        ),
        (
            "src/fast_engine.hpp",
            "class FastEngine : public Engine { public: void tick() override {} };\n",
        ),
        (
            "src/context.hpp",
            "class Context { public: Engine* engine; };\n",
        ),
        (
            "src/main.cpp",
            "void run(Context* ctx) { ctx->engine->tick(); }\n",
        ),
    ]);

    let edges = call_edges_from(&res, "src/main.cpp::run");
    assert!(
        edges.iter().any(|(dst, r)| {
            *dst == "src/engine.hpp::Engine.tick"
                && matches!(r, Some(Resolution::ReceiverType { .. }))
        }),
        "C++ cross-file `ctx->engine->tick()` must resolve to Engine.tick: {edges:?}"
    );
    assert!(
        edges.iter().any(|(dst, r)| {
            *dst == "src/fast_engine.hpp::FastEngine.tick"
                && matches!(r, Some(Resolution::Dispatch { .. }))
        }),
        "C++ cross-file `ctx->engine->tick()` must dispatch to FastEngine.tick: {edges:?}"
    );
}

#[test]
fn php_cross_file_field_access_resolves() {
    let res = resolve_files(&[
        (
            "src/Engine.php",
            "<?php class Engine { public function tick() {} }\n",
        ),
        (
            "src/Context.php",
            "<?php class Context { public Engine $engine; }\n",
        ),
        (
            "src/Main.php",
            "<?php class Main { public function run() { $ctx = new Context(); $ctx->engine->tick(); } }\n",
        ),
    ]);

    let edges = call_edges_from(&res, "src/Main.php::Main.run");
    assert!(
        edges.iter().any(|(dst, _)| dst.ends_with("Engine.tick")),
        "PHP cross-file `$ctx->engine->tick()` must resolve to Engine.tick: {edges:?}"
    );
}

#[test]
fn cross_file_ambiguous_owner_or_field_type_fails_closed() {
    let res = resolve_files(&[
        (
            "src/a/Engine.java",
            "public class Engine { public void tick() {} }\n",
        ),
        (
            "src/b/Engine.java",
            "public class Engine { public void tick() {} }\n",
        ),
        (
            "src/Context.java",
            "public class Context { public Engine engine; }\n",
        ),
        (
            "src/Main.java",
            "public class Main { void run(Context ctx) { ctx.engine.tick(); } }\n",
        ),
    ]);

    let edges = call_edges_from(&res, "src/Main.java::Main.run");
    assert!(
        edges.is_empty(),
        "Ambiguous cross-file field type `Engine` must fail closed without guessing: {edges:?}"
    );
}

// ---------------------------------------------------------------------------
// 3. Package/namespace-qualified static calls in Java & C#
// ---------------------------------------------------------------------------

#[test]
fn java_and_csharp_package_namespace_qualified_calls_still_resolve() {
    let java_res = resolve_files(&[
        (
            "src/java/util/Collections.java",
            "package java.util;\npublic class Collections { public static void emptyList() {} }\n",
        ),
        (
            "src/App.java",
            "public class App { void run() { java.util.Collections.emptyList(); } }\n",
        ),
    ]);
    let java_edges = call_edges_from(&java_res, "src/App.java::App.run");
    assert!(
        java_edges
            .iter()
            .any(|(dst, _)| *dst == "src/java/util/Collections.java::Collections.emptyList"),
        "Java `java.util.Collections.emptyList()` must still resolve: {java_edges:?}"
    );

    let csharp_res = resolve_files(&[
        (
            "src/Console.cs",
            "namespace System { public class Console { public static void WriteLine(string s) {} } }\n",
        ),
        (
            "src/App.cs",
            "public class App { public void Run() { System.Console.WriteLine(\"hi\"); } }\n",
        ),
    ]);
    let csharp_edges = call_edges_from(&csharp_res, "src/App.cs::App.Run");
    assert!(
        csharp_edges
            .iter()
            .any(|(dst, _)| dst.ends_with("Console.WriteLine")),
        "C# `System.Console.WriteLine()` must still resolve: {csharp_edges:?}"
    );
}

#[test]
fn java_unknown_field_on_typed_local_does_not_hijack_class_via_package_fallback() {
    let res = resolve_files(&[
        (
            "src/Utils.java",
            "public class Utils { public static void helper() {} }\n",
        ),
        ("src/Context.java", "public class Context {}\n"),
        (
            "src/App.java",
            "public class App { void run(Context ctx) { ctx.Utils.helper(); } }\n",
        ),
    ]);
    let edges = call_edges_from(&res, "src/App.java::App.run");
    assert!(
        !edges.iter().any(|(dst, _)| dst.ends_with("Utils.helper")),
        "`ctx.Utils.helper()` on a local `ctx` must not fall back to class `Utils`: {edges:?}"
    );
}
