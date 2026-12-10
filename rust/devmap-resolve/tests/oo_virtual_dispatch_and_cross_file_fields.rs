//! Resolver-only virtual dispatch and cross-file field typing for
//! Java, C#, C++ (`CStyle`), PHP, and Ruby.

use devmap_extract::model::EdgeKind;
use devmap_extract::{extract_file, Extraction};
use devmap_resolve::model::{Resolution, ResolutionKind, ResolutionResult, ResolvedEdge};
use devmap_resolve::Resolver;

fn resolve(files: &[(&str, &str)]) -> (Vec<Extraction>, ResolutionResult) {
    let extractions: Vec<Extraction> = files
        .iter()
        .map(|(path, source)| extract_file(path, source))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    (extractions, resolution)
}

fn calls_from<'a>(result: &'a ResolutionResult, caller_suffix: &str) -> Vec<&'a ResolvedEdge> {
    result
        .edges
        .iter()
        .filter(|edge| {
            edge.edge_kind == EdgeKind::Calls && edge.source_symbol.ends_with(caller_suffix)
        })
        .collect()
}

fn kind(edge: &ResolvedEdge) -> ResolutionKind {
    edge.resolution
        .as_deref()
        .map(Resolution::kind)
        .expect("evidence")
}

fn dispatch_targets(edges: &[&ResolvedEdge]) -> Vec<String> {
    let mut targets: Vec<String> = edges
        .iter()
        .filter(|edge| kind(edge) == ResolutionKind::Dispatch)
        .map(|edge| {
            edge.target_symbol
                .rsplit("::")
                .next()
                .unwrap_or(&edge.target_symbol)
                .to_string()
        })
        .collect();
    targets.sort();
    targets
}

#[test]
fn java_interface_and_base_class_virtual_dispatch() {
    let (_, result) = resolve(&[
        (
            "src/Greeter.java",
            "public interface Greeter { String greet(); }\n",
        ),
        (
            "src/FormalGreeter.java",
            "public class FormalGreeter implements Greeter { public String greet() { return \"Good day\"; } }\n",
        ),
        (
            "src/CasualGreeter.java",
            "public class CasualGreeter implements Greeter { public String greet() { return \"Hi\"; } }\n",
        ),
        (
            "src/Runner.java",
            "public class Runner {\n\
             \tpublic String run(Greeter g) { return g.greet(); }\n\
             \tpublic String runConcrete(FormalGreeter f) { return f.greet(); }\n\
             }\n",
        ),
    ]);

    let edges = calls_from(&result, "Runner.run");
    assert!(
        edges.iter().any(|edge| {
            kind(edge) == ResolutionKind::ReceiverType
                && edge.target_symbol.ends_with("::Greeter.greet")
        }),
        "expected direct ReceiverType edge to Greeter.greet: {edges:?}"
    );
    assert_eq!(
        dispatch_targets(&edges),
        vec!["CasualGreeter.greet", "FormalGreeter.greet"],
        "expected Dispatch edges to both Java implementers: {edges:?}"
    );

    let concrete = calls_from(&result, "Runner.runConcrete");
    assert!(
        concrete.iter().any(|edge| {
            kind(edge) == ResolutionKind::ReceiverType
                && edge.target_symbol.ends_with("::FormalGreeter.greet")
        }),
        "expected direct ReceiverType edge on concrete Java receiver: {concrete:?}"
    );
    assert!(
        dispatch_targets(&concrete).is_empty(),
        "concrete leaf class must not emit Dispatch edges: {concrete:?}"
    );
}

#[test]
fn csharp_interface_virtual_dispatch() {
    let (_, result) = resolve(&[
        (
            "src/IGreeter.cs",
            "public interface IGreeter { string Greet(); }\n",
        ),
        (
            "src/FormalGreeter.cs",
            "public class FormalGreeter : IGreeter { public string Greet() { return \"Hello\"; } }\n",
        ),
        (
            "src/CasualGreeter.cs",
            "public class CasualGreeter : IGreeter { public string Greet() { return \"Hey\"; } }\n",
        ),
        (
            "src/Runner.cs",
            "public class Runner {\n\
             \tprivate IGreeter g;\n\
             \tpublic string Run() { return g.Greet(); }\n\
             }\n",
        ),
    ]);

    let edges = calls_from(&result, "Runner.Run");
    assert!(
        edges.iter().any(|edge| {
            kind(edge) == ResolutionKind::ReceiverType
                && edge.target_symbol.ends_with("::IGreeter.Greet")
        }),
        "expected direct ReceiverType edge to IGreeter.Greet: {edges:?}"
    );
    assert_eq!(
        dispatch_targets(&edges),
        vec!["CasualGreeter.Greet", "FormalGreeter.Greet"],
        "expected Dispatch edges to both C# implementers: {edges:?}"
    );
}

#[test]
fn cpp_base_class_virtual_dispatch() {
    let (_, result) = resolve(&[
        (
            "src/base.hpp",
            "class BaseWorker { public: virtual void work() {} };\n",
        ),
        (
            "src/fast.hpp",
            "class FastWorker : public BaseWorker { public: void work() override {} };\n",
        ),
        (
            "src/slow.hpp",
            "class SlowWorker : public BaseWorker { public: void work() override {} };\n",
        ),
        (
            "src/runner.cpp",
            "void drive(BaseWorker* w) { w->work(); }\n",
        ),
    ]);

    let edges = calls_from(&result, "drive");
    assert!(
        edges.iter().any(|edge| {
            kind(edge) == ResolutionKind::ReceiverType
                && edge.target_symbol.ends_with("::BaseWorker.work")
        }),
        "expected direct ReceiverType edge to BaseWorker.work: {edges:?}"
    );
    assert_eq!(
        dispatch_targets(&edges),
        vec!["FastWorker.work", "SlowWorker.work"],
        "expected Dispatch edges to both C++ subclasses: {edges:?}"
    );
}

#[test]
fn php_interface_virtual_dispatch() {
    let (_, result) = resolve(&[
        (
            "src/Worker.php",
            "<?php\ninterface Worker { public function work(); }\n",
        ),
        (
            "src/FastWorker.php",
            "<?php\nclass FastWorker implements Worker { public function work() {} }\n",
        ),
        (
            "src/SlowWorker.php",
            "<?php\nclass SlowWorker implements Worker { public function work() {} }\n",
        ),
        (
            "src/Runner.php",
            "<?php\nclass Runner {\n\
             \tpublic Worker $w;\n\
             \tpublic function drive() { $this->w->work(); }\n\
             }\n",
        ),
    ]);

    let edges = calls_from(&result, "Runner.drive");
    assert!(
        edges.iter().any(|edge| {
            kind(edge) == ResolutionKind::ReceiverType
                && edge.target_symbol.ends_with("::Worker.work")
        }),
        "expected direct ReceiverType edge to Worker.work: {edges:?}"
    );
    assert_eq!(
        dispatch_targets(&edges),
        vec!["FastWorker.work", "SlowWorker.work"],
        "expected Dispatch edges to both PHP implementers: {edges:?}"
    );
}

#[test]
fn ruby_base_class_virtual_dispatch() {
    let (_, result) = resolve(&[
        (
            "lib/worker.rb",
            "class BaseWorker\n  def work\n  end\nend\n",
        ),
        (
            "lib/fast_worker.rb",
            "class FastWorker < BaseWorker\n  def work\n  end\nend\n",
        ),
        (
            "lib/slow_worker.rb",
            "class SlowWorker < BaseWorker\n  def work\n  end\nend\n",
        ),
        (
            "lib/runner.rb",
            "def drive\n  w = BaseWorker.new\n  w.work\nend\n",
        ),
    ]);

    let edges = calls_from(&result, "drive");
    assert!(
        edges.iter().any(|edge| {
            kind(edge) == ResolutionKind::ReceiverType
                && edge.target_symbol.ends_with("::BaseWorker.work")
        }),
        "expected direct ReceiverType edge to BaseWorker.work: {edges:?}"
    );
    assert_eq!(
        dispatch_targets(&edges),
        vec!["FastWorker.work", "SlowWorker.work"],
        "expected Dispatch edges to both Ruby subclasses: {edges:?}"
    );
}

#[test]
fn production_caller_filters_out_test_only_subtypes() {
    let (_, result) = resolve(&[
        (
            "src/main/java/Greeter.java",
            "public interface Greeter { String greet(); }\n",
        ),
        (
            "src/main/java/ProdGreeter.java",
            "public class ProdGreeter implements Greeter { public String greet() { return \"prod\"; } }\n",
        ),
        (
            "src/test/java/FakeGreeterTest.java",
            "public class FakeGreeter implements Greeter { public String greet() { return \"fake\"; } }\n",
        ),
        (
            "src/main/java/Runner.java",
            "public class Runner { public String run(Greeter g) { return g.greet(); } }\n",
        ),
    ]);

    let edges = calls_from(&result, "Runner.run");
    assert_eq!(
        dispatch_targets(&edges),
        vec!["ProdGreeter.greet"],
        "production caller must not dispatch to test-only subtype: {edges:?}"
    );
}

#[test]
fn dispatch_fanout_cap_prevents_edge_explosion() {
    let mut files: Vec<(String, String)> = vec![(
        "src/Handler.java".to_string(),
        "public interface Handler { void handle(); }\n".to_string(),
    )];
    for i in 1..=17 {
        files.push((
            format!("src/Impl{i:02}.java"),
            format!("public class Impl{i:02} implements Handler {{ public void handle() {{}} }}\n"),
        ));
    }
    files.push((
        "src/Runner.java".to_string(),
        "public class Runner { public void run(Handler h) { h.handle(); } }\n".to_string(),
    ));
    let refs: Vec<(&str, &str)> = files
        .iter()
        .map(|(p, s)| (p.as_str(), s.as_str()))
        .collect();
    let (_, result) = resolve(&refs);

    let edges = calls_from(&result, "Runner.run");
    assert!(
        edges.iter().any(|edge| {
            kind(edge) == ResolutionKind::ReceiverType
                && edge.target_symbol.ends_with("::Handler.handle")
        }),
        "direct edge must remain when fanout exceeds cap: {edges:?}"
    );
    assert!(
        dispatch_targets(&edges).is_empty(),
        "fanout past DISPATCH_FANOUT_CAP (16) must not emit Dispatch edges: {edges:?}"
    );
    assert!(
        result.unresolved.iter().any(|row| {
            row.source_symbol.ends_with("Runner.run")
                && row.callee_name == "handle"
                && matches!(&row.resolution, Resolution::Dispatch { candidates, .. } if candidates.len() == 17)
        }),
        "fanout past cap must be recorded in unresolved ledger: {:?}",
        result.unresolved
    );
}

#[test]
fn cross_file_field_typing_for_cpp_php_java_and_csharp() {
    // C++: cross-file field chain h->engine->tick()
    let (_, cpp_res) = resolve(&[
        (
            "src/engine.hpp",
            "class Engine { public: void tick() {} };\n",
        ),
        (
            "src/holder.hpp",
            "class Holder { public: Engine* engine; };\n",
        ),
        (
            "src/runner.cpp",
            "void drive(Holder* h) { h->engine->tick(); }\n",
        ),
    ]);
    let cpp_edges = calls_from(&cpp_res, "drive");
    assert!(
        cpp_edges.iter().any(|edge| {
            kind(edge) == ResolutionKind::ReceiverType
                && edge.target_symbol.ends_with("::Engine.tick")
        }),
        "expected C++ cross-file field call h->engine->tick() to resolve to Engine.tick: {cpp_edges:?}"
    );

    // PHP: cross-file field chain $this->holder->engine->tick()
    let (_, php_res) = resolve(&[
        (
            "src/Engine.php",
            "<?php\nclass Engine { public function tick() {} }\n",
        ),
        (
            "src/Holder.php",
            "<?php\nclass Holder { public Engine $engine; }\n",
        ),
        (
            "src/Runner.php",
            "<?php\nclass Runner {\n\
             \tpublic Holder $holder;\n\
             \tpublic function drive() { $this->holder->engine->tick(); }\n\
             }\n",
        ),
    ]);
    let php_edges = calls_from(&php_res, "Runner.drive");
    assert!(
        php_edges.iter().any(|edge| {
            kind(edge) == ResolutionKind::ReceiverType
                && edge.target_symbol.ends_with("::Engine.tick")
        }),
        "expected PHP cross-file field call $this->holder->engine->tick() to resolve to Engine.tick: {php_edges:?}"
    );

    // Java: cross-file field lookup on a Holder declared in another file.
    // Note: `langcalls/java.rs` truncates `h.engine.tick()` to receiver "engine",
    // so we set `receiver_expr = Some("h.engine")` to exercise the resolver's
    // cross-file `field_type_through` path directly without touching the extractor.
    let mut java_exts: Vec<Extraction> = [
        (
            "src/Engine.java",
            "public class Engine { public void tick() {} }\n",
        ),
        (
            "src/Holder.java",
            "public class Holder { public Engine engine; }\n",
        ),
        (
            "src/Runner.java",
            "public class Runner { public void drive(Holder h) { h.engine.tick(); } }\n",
        ),
    ]
    .iter()
    .map(|(p, s)| extract_file(p, s))
    .collect();
    for call in &mut java_exts[2].calls {
        if call.callee_name == "tick" {
            call.receiver_expr = Some("h.engine".to_string());
        }
    }
    let mut java_resolver = Resolver::new();
    java_resolver.index_extractions(&java_exts);
    let java_res = java_resolver.resolve_all(&java_exts).unwrap();
    let java_edges = calls_from(&java_res, "Runner.drive");
    assert!(
        java_edges.iter().any(|edge| {
            kind(edge) == ResolutionKind::ReceiverType
                && edge.target_symbol.ends_with("::Engine.tick")
        }),
        "expected Java cross-file field call h.engine.tick() to resolve to Engine.tick: {java_edges:?}"
    );

    // C#: cross-file field lookup on a Holder declared in another file.
    let mut cs_exts: Vec<Extraction> = [
        (
            "src/Engine.cs",
            "public class Engine { public void Tick() {} }\n",
        ),
        (
            "src/Holder.cs",
            "public class Holder { public Engine engine; }\n",
        ),
        (
            "src/Runner.cs",
            "public class Runner { private Holder h; public void Drive() { h.engine.Tick(); } }\n",
        ),
    ]
    .iter()
    .map(|(p, s)| extract_file(p, s))
    .collect();
    for call in &mut cs_exts[2].calls {
        if call.callee_name == "Tick" {
            call.receiver_expr = Some("h.engine".to_string());
        }
    }
    let mut cs_resolver = Resolver::new();
    cs_resolver.index_extractions(&cs_exts);
    let cs_res = cs_resolver.resolve_all(&cs_exts).unwrap();
    let cs_edges = calls_from(&cs_res, "Runner.Drive");
    assert!(
        cs_edges.iter().any(|edge| {
            kind(edge) == ResolutionKind::ReceiverType
                && edge.target_symbol.ends_with("::Engine.Tick")
        }),
        "expected C# cross-file field call h.engine.Tick() to resolve to Engine.Tick: {cs_edges:?}"
    );

    // Ruby: cross-file field chain `h.engine.tick` when Holder declares an
    // indexed `engine` field typed as `Engine` in another file.
    let mut rb_exts: Vec<Extraction> = [
        ("lib/engine.rb", "class Engine\n  def tick\n  end\nend\n"),
        ("lib/holder.rb", "class Holder\nend\n"),
        (
            "lib/runner.rb",
            "def drive\n  h = Holder.new\n  h.engine.tick\nend\n",
        ),
    ]
    .iter()
    .map(|(p, s)| extract_file(p, s))
    .collect();
    rb_exts[1]
        .references
        .push(devmap_extract::model::ExtractedReference {
            name: "Engine".to_string(),
            kind: devmap_extract::model::ReferenceKind::Type,
            span: devmap_extract::model::Span {
                start_byte: 0,
                end_byte: 6,
            },
            enclosing_symbol: Some("lib/holder.rb::Holder".to_string()),
            assigned_to: Some("engine".to_string()),
            receiver_expr: None,
        });
    let mut rb_resolver = Resolver::new();
    rb_resolver.index_extractions(&rb_exts);
    let rb_res = rb_resolver.resolve_all(&rb_exts).unwrap();
    let rb_edges = calls_from(&rb_res, "drive");
    assert!(
        rb_edges.iter().any(|edge| {
            kind(edge) == ResolutionKind::ReceiverType
                && edge.target_symbol.ends_with("::Engine.tick")
        }),
        "expected Ruby cross-file field call h.engine.tick to resolve to Engine.tick: {rb_edges:?}"
    );
}

#[test]
fn cross_file_field_typing_abstains_on_ambiguous_field_type() {
    let (_, result) = resolve(&[
        (
            "src/a/Engine.php",
            "<?php\nclass Engine { public function tick() {} }\n",
        ),
        (
            "src/b/Engine.php",
            "<?php\nclass Engine { public function tick() {} }\n",
        ),
        (
            "src/Holder.php",
            "<?php\nclass Holder { public Engine $engine; }\n",
        ),
        (
            "src/Runner.php",
            "<?php\nclass Runner {\n\
             \tpublic Holder $holder;\n\
             \tpublic function drive() { $this->holder->engine->tick(); }\n\
             }\n",
        ),
    ]);

    let edges = calls_from(&result, "Runner.drive");
    assert!(
        !edges
            .iter()
            .any(|edge| kind(edge) == ResolutionKind::ReceiverType),
        "ambiguous cross-file field type must abstain rather than guess: {edges:?}"
    );
}
