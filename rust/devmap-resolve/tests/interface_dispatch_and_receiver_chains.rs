//! Interface-only dispatch, Ruby mixin dispatch, structured receiver chains,
//! and cross-file `field_type_through` across Java, C#, C++/ObjC, PHP, and Ruby.

use devmap_extract::extract_file;
use devmap_extract::model::{EdgeKind, Extraction, LocalBinding};
use devmap_resolve::model::{Resolution, ResolvedEdge};
use devmap_resolve::resolver::Resolver;

fn resolve(
    files: &[(&str, &str)],
) -> (
    Vec<ResolvedEdge>,
    Vec<devmap_resolve::model::UnresolvedReference>,
) {
    let extractions: Vec<Extraction> = files
        .iter()
        .map(|(path, src)| extract_file(path, src))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let result = resolver.resolve_all(&extractions).unwrap();
    (result.edges, result.unresolved)
}

fn call_targets(edges: &[ResolvedEdge], source_file: &str) -> Vec<(String, &'static str)> {
    edges
        .iter()
        .filter(|e| e.edge_kind == EdgeKind::Calls && e.source_file == source_file)
        .map(|e| {
            let tag = match e.resolution.as_deref() {
                Some(Resolution::Dispatch { .. }) => "Dispatch",
                Some(Resolution::ReceiverType { .. }) => "ReceiverType",
                Some(Resolution::ImportScoped { .. }) => "ImportScoped",
                Some(Resolution::SameFile { .. }) => "SameFile",
                Some(Resolution::SamePackage { .. }) => "SamePackage",
                _ => "Other",
            };
            (e.target_symbol.clone(), tag)
        })
        .collect()
}

// ------------------------------------------------------------------ Java

#[test]
fn java_interface_dispatches_while_concrete_base_does_not_and_test_impls_filter() {
    let iface = r#"
package com.example;

public interface Greeter {
    void greet();
}
"#;
    let prod_impl = r#"
package com.example;

public class EnglishGreeter implements Greeter {
    public void greet() {}
}
"#;
    let test_impl = r#"
package com.example;

public class FakeGreeter implements Greeter {
    public void greet() {}
}
"#;
    let concrete_base = r#"
package com.example;

public class ConcreteBase {
    public void helper() {}
}
"#;
    let concrete_sub = r#"
package com.example;

public class ConcreteSub extends ConcreteBase {
    public void helper() {}
}
"#;
    let prod_caller = r#"
package com.example;

public class App {
    void run(Greeter g, ConcreteBase base) {
        g.greet();
        base.helper();
    }
}
"#;
    let test_caller = r#"
package com.example;

public class AppTest {
    void testRun(Greeter g) {
        g.greet();
    }
}
"#;

    let (edges, _) = resolve(&[
        ("src/main/java/Greeter.java", iface),
        ("src/main/java/EnglishGreeter.java", prod_impl),
        ("src/test/java/FakeGreeterTest.java", test_impl),
        ("src/main/java/ConcreteBase.java", concrete_base),
        ("src/main/java/ConcreteSub.java", concrete_sub),
        ("src/main/java/App.java", prod_caller),
        ("src/test/java/AppTest.java", test_caller),
    ]);

    let prod = call_targets(&edges, "src/main/java/App.java");
    assert!(
        prod.contains(&(
            "src/main/java/Greeter.java::Greeter.greet".to_string(),
            "ReceiverType"
        )),
        "expected direct interface edge, got: {prod:?}"
    );
    assert!(
        prod.contains(&(
            "src/main/java/EnglishGreeter.java::EnglishGreeter.greet".to_string(),
            "Dispatch"
        )),
        "expected Dispatch edge to production implementer, got: {prod:?}"
    );
    assert!(
        !prod.iter().any(|(t, _)| t.contains("FakeGreeter.greet")),
        "production caller must filter out test-only implementer: {prod:?}"
    );
    assert!(
        prod.contains(&(
            "src/main/java/ConcreteBase.java::ConcreteBase.helper".to_string(),
            "ReceiverType"
        )),
        "expected direct ReceiverType edge on concrete base, got: {prod:?}"
    );
    assert!(
        !prod.iter().any(|(t, _)| t.contains("ConcreteSub.helper")),
        "concrete base class call must not fan out to subclass: {prod:?}"
    );

    let test = call_targets(&edges, "src/test/java/AppTest.java");
    assert!(
        test.contains(&(
            "src/test/java/FakeGreeterTest.java::FakeGreeter.greet".to_string(),
            "Dispatch"
        )),
        "test caller should reach test-only implementer: {test:?}"
    );
}

#[test]
fn java_dispatch_enforces_fanout_cap() {
    let iface = "package p; public interface Worker { void work(); }\n";
    let caller = "package p; public class Runner { void go(Worker w) { w.work(); } }\n";

    let mut owned: Vec<(String, String)> = vec![
        ("src/Worker.java".to_string(), iface.to_string()),
        ("src/Runner.java".to_string(), caller.to_string()),
    ];
    // 17 implementers exceeds DISPATCH_FANOUT_CAP (16).
    for i in 0..17 {
        owned.push((
            format!("src/Impl{i}.java"),
            format!(
                "package p; public class Impl{i} implements Worker {{ public void work() {{}} }}\n"
            ),
        ));
    }
    let refs: Vec<(&str, &str)> = owned
        .iter()
        .map(|(p, s)| (p.as_str(), s.as_str()))
        .collect();
    let (edges, unresolved) = resolve(&refs);

    let runner_edges = call_targets(&edges, "src/Runner.java");
    assert!(
        runner_edges.contains(&("src/Worker.java::Worker.work".to_string(), "ReceiverType")),
        "direct interface edge should remain when cap is exceeded: {runner_edges:?}"
    );
    assert!(
        !runner_edges.iter().any(|(_, tag)| *tag == "Dispatch"),
        "fan-out past DISPATCH_FANOUT_CAP must emit no Dispatch edges: {runner_edges:?}"
    );
    assert!(
        unresolved.iter().any(|u| {
            u.source_file == "src/Runner.java"
                && u.callee_name == "work"
                && matches!(*u.resolution, Resolution::Dispatch { ref candidates, .. } if candidates.len() == 17)
        }),
        "expected unresolved Dispatch row recording all 17 candidates"
    );
}

#[test]
fn java_structured_receiver_chains_resolve_cross_file_fields_and_qualified_static_calls() {
    let clock = r#"
package com.example;

public class Clock {
    public void tick() {}
}
"#;
    let engine = r#"
package com.example;

public class Engine {
    public Clock clock;
}
"#;
    let ctx = r#"
package com.example;

public class Context {
    public Engine engine;
}
"#;
    let util = r#"
package com.util;

public class Util {
    public static void helper() {}
}
"#;
    let app = r#"
package com.example;

public class App {
    void run(Context ctx) {
        ctx.engine.clock.tick();
        com.util.Util.helper();
    }
}
"#;

    let (edges, _) = resolve(&[
        ("src/Clock.java", clock),
        ("src/Engine.java", engine),
        ("src/Context.java", ctx),
        ("src/Util.java", util),
        ("src/App.java", app),
    ]);

    let app_edges = call_targets(&edges, "src/App.java");
    assert!(
        app_edges.contains(&("src/Clock.java::Clock.tick".to_string(), "ReceiverType")),
        "nested cross-file Java field chain must resolve to Clock.tick: {app_edges:?}"
    );
    assert!(
        app_edges.contains(&("src/Util.java::Util.helper".to_string(), "ImportScoped")),
        "package-qualified Java static call must resolve directly to Util.helper: {app_edges:?}"
    );
}

// ------------------------------------------------------------------ C#

#[test]
fn csharp_interface_dispatch_and_structured_chains() {
    let iface = r#"
namespace Demo {
    public interface IGreeter {
        void Greet();
    }
    public class ConcreteBase {
        public void Helper() {}
    }
    public class ConcreteSub : ConcreteBase {
        public void Helper() {}
    }
}
"#;
    let prod_impl = r#"
namespace Demo {
    public class ProdGreeter : IGreeter {
        public void Greet() {}
    }
}
"#;
    let test_impl = r#"
namespace Demo {
    public class FakeGreeter : IGreeter {
        public void Greet() {}
    }
}
"#;
    let clock = r#"
namespace Demo {
    public class Clock {
        public void Tick() {}
    }
}
"#;
    let engine = r#"
namespace Demo {
    public class Engine {
        public Clock Clock;
    }
}
"#;
    let ctx = r#"
namespace Demo {
    public class Context {
        public Engine Engine;
    }
}
"#;
    let util = r#"
namespace OtherNs {
    public class Util {
        public static void Helper() {}
    }
}
"#;
    let app = r#"
namespace Demo {
    public class App {
        public IGreeter Greeter;
        public ConcreteBase Base;
        public Context Ctx;
        public void Run() {
            this.Greeter.Greet();
            this.Base.Helper();
            this.Ctx.Engine.Clock.Tick();
            OtherNs.Util.Helper();
        }
    }
}
"#;

    let (edges, _) = resolve(&[
        ("src/Types.cs", iface),
        ("src/ProdGreeter.cs", prod_impl),
        ("tests/FakeGreeterTest.cs", test_impl),
        ("src/Clock.cs", clock),
        ("src/Engine.cs", engine),
        ("src/Context.cs", ctx),
        ("src/Util.cs", util),
        ("src/App.cs", app),
    ]);

    let app_edges = call_targets(&edges, "src/App.cs");
    assert!(
        app_edges.contains(&("src/Types.cs::IGreeter.Greet".to_string(), "ReceiverType")),
        "expected direct C# interface edge: {app_edges:?}"
    );
    assert!(
        app_edges.contains(&(
            "src/ProdGreeter.cs::ProdGreeter.Greet".to_string(),
            "Dispatch"
        )),
        "expected Dispatch edge to C# production implementer: {app_edges:?}"
    );
    assert!(
        !app_edges
            .iter()
            .any(|(t, _)| t.contains("FakeGreeter.Greet")),
        "production caller must filter out C# test implementer: {app_edges:?}"
    );
    assert!(
        !app_edges
            .iter()
            .any(|(t, _)| t.contains("ConcreteSub.Helper")),
        "C# concrete base class call must not fan out to subclass: {app_edges:?}"
    );
    assert!(
        app_edges.contains(&("src/Clock.cs::Clock.Tick".to_string(), "ReceiverType")),
        "nested cross-file C# field chain must resolve to Clock.Tick: {app_edges:?}"
    );
    assert!(
        app_edges.contains(&("src/Util.cs::Util.Helper".to_string(), "ImportScoped")),
        "namespace-qualified C# static call must resolve directly to Util.Helper: {app_edges:?}"
    );
}

// ------------------------------------------------------------------ C++ / CStyle

#[test]
fn cpp_concrete_base_does_not_fan_out_and_cross_file_field_chains_resolve() {
    let base_hpp = r#"
class Base {
public:
    void helper() {}
};
class Sub : public Base {
public:
    void helper() {}
};
"#;
    let engine_hpp = r#"
class Engine {
public:
    void tick() {}
};
"#;
    let ctx_hpp = r#"
#include "engine.hpp"
class Context {
public:
    Engine* engine;
};
"#;
    let app_cpp = r#"
#include "base.hpp"
#include "ctx.hpp"
void run(Base* b, Context* ctx) {
    b->helper();
    ctx->engine->tick();
}
"#;

    let (edges, _) = resolve(&[
        ("src/base.hpp", base_hpp),
        ("src/engine.hpp", engine_hpp),
        ("src/ctx.hpp", ctx_hpp),
        ("src/app.cpp", app_cpp),
    ]);

    let app_edges = call_targets(&edges, "src/app.cpp");
    assert!(
        app_edges.contains(&("src/base.hpp::Base.helper".to_string(), "ReceiverType")),
        "expected direct ReceiverType edge on C++ concrete base: {app_edges:?}"
    );
    assert!(
        !app_edges.iter().any(|(t, _)| t.contains("Sub.helper")),
        "C++ concrete base class call must not fan out to subclass: {app_edges:?}"
    );
    assert!(
        app_edges.contains(&("src/engine.hpp::Engine.tick".to_string(), "ReceiverType")),
        "cross-file C++ arrow field chain must resolve to Engine.tick: {app_edges:?}"
    );
}

#[test]
fn cstyle_interface_protocol_dispatches_via_protocol_dispatch() {
    use devmap_extract::model::{ExtractedReference, ReferenceKind, Span, SymbolKind};

    let span = Span {
        start_byte: 0,
        end_byte: 1,
    };
    let mut iface_ext = extract_file(
        "src/Greeter.hpp",
        "class Greeter { public: void greet() {} };\n",
    );
    for sym in &mut iface_ext.symbols {
        if sym.name == "Greeter" {
            sym.kind = SymbolKind::Interface;
        }
    }

    let mut prod_ext = extract_file(
        "src/ProdGreeter.cpp",
        "class ProdGreeter { public: void greet() {} };\n",
    );
    prod_ext.references.push(ExtractedReference {
        name: "Greeter".to_string(),
        kind: ReferenceKind::HeritageInterface,
        span: span.clone(),
        enclosing_symbol: Some("src/ProdGreeter.cpp::ProdGreeter".to_string()),
        assigned_to: None,
        receiver_expr: None,
        receiver_chain: None,
        access_mode: None,
    });

    let mut test_ext = extract_file(
        "tests/FakeGreeterTest.cpp",
        "class FakeGreeter { public: void greet() {} };\n",
    );
    test_ext.references.push(ExtractedReference {
        name: "Greeter".to_string(),
        kind: ReferenceKind::HeritageInterface,
        span,
        enclosing_symbol: Some("tests/FakeGreeterTest.cpp::FakeGreeter".to_string()),
        assigned_to: None,
        receiver_expr: None,
        receiver_chain: None,
        access_mode: None,
    });

    let caller_ext = extract_file(
        "src/caller.cpp",
        "void invoke(Greeter* g) { g->greet(); }\n",
    );

    let extractions = vec![iface_ext, prod_ext, test_ext, caller_ext];
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let edges = resolver.resolve_all(&extractions).unwrap().edges;

    let caller_edges = call_targets(&edges, "src/caller.cpp");
    assert!(
        caller_edges.contains(&("src/Greeter.hpp::Greeter.greet".to_string(), "ReceiverType")),
        "expected direct CStyle interface edge: {caller_edges:?}"
    );
    assert!(
        caller_edges.contains(&(
            "src/ProdGreeter.cpp::ProdGreeter.greet".to_string(),
            "Dispatch"
        )),
        "expected Dispatch edge to CStyle interface conformer: {caller_edges:?}"
    );
    assert!(
        !caller_edges
            .iter()
            .any(|(t, _)| t.contains("FakeGreeter.greet")),
        "CStyle production caller must filter out test-only conformer: {caller_edges:?}"
    );
}

// ------------------------------------------------------------------ PHP

#[test]
fn php_interface_dispatch_and_cross_file_field_chain() {
    let iface = r#"<?php
interface Greeter {
    public function greet();
}
class ConcreteBase {
    public function helper() {}
}
class ConcreteSub extends ConcreteBase {
    public function helper() {}
}
"#;
    let prod_impl = r#"<?php
class ProdGreeter implements Greeter {
    public function greet() {}
}
"#;
    let test_impl = r#"<?php
class FakeGreeter implements Greeter {
    public function greet() {}
}
"#;
    let engine = r#"<?php
class Engine {
    public function tick() {}
}
"#;
    let ctx = r#"<?php
class Context {
    public Engine $engine;
}
"#;
    let app = r#"<?php
class App {
    public Greeter $g;
    public ConcreteBase $b;
    public Context $ctx;
    public function run() {
        $this->g->greet();
        $this->b->helper();
        $this->ctx->engine->tick();
    }
}
"#;

    let (edges, _) = resolve(&[
        ("src/Types.php", iface),
        ("src/ProdGreeter.php", prod_impl),
        ("tests/FakeGreeterTest.php", test_impl),
        ("src/Engine.php", engine),
        ("src/Context.php", ctx),
        ("src/App.php", app),
    ]);

    let app_edges = call_targets(&edges, "src/App.php");
    assert!(
        app_edges.contains(&("src/Types.php::Greeter.greet".to_string(), "ReceiverType")),
        "expected direct PHP interface edge: {app_edges:?}"
    );
    assert!(
        app_edges.contains(&(
            "src/ProdGreeter.php::ProdGreeter.greet".to_string(),
            "Dispatch"
        )),
        "expected Dispatch edge to PHP production implementer: {app_edges:?}"
    );
    assert!(
        !app_edges
            .iter()
            .any(|(t, _)| t.contains("FakeGreeter.greet")),
        "PHP production caller must filter out test implementer: {app_edges:?}"
    );
    assert!(
        !app_edges
            .iter()
            .any(|(t, _)| t.contains("ConcreteSub.helper")),
        "PHP concrete base class call must not fan out to subclass: {app_edges:?}"
    );
    assert!(
        app_edges.contains(&("src/Engine.php::Engine.tick".to_string(), "ReceiverType")),
        "cross-file PHP field chain must resolve to Engine.tick: {app_edges:?}"
    );
}

// ------------------------------------------------------------------ Ruby

#[test]
fn ruby_mixin_dispatch_and_cross_file_field_chain() {
    let mixin = r#"
module Greeter
  def greet
    "hi"
  end
end

class ConcreteBase
  def helper
    1
  end
end

class ConcreteSub < ConcreteBase
  def helper
    2
  end
end
"#;
    let prod_impl = r#"
class ProdGreeter
  include Greeter
  def greet
    "hello"
  end
end
"#;
    let test_impl = r#"
class FakeGreeter
  include Greeter
  def greet
    "fake"
  end
end
"#;
    let engine = r#"
class Engine
  def tick
    1
  end
end
"#;
    let ctx = r#"
class Context
  def initialize
    @engine = Engine.new
  end
end
"#;
    let app_src = r#"
def run(g)
  g.greet
  b = ConcreteBase.new
  b.helper
  ctx = Context.new
  ctx.engine.tick
end
"#;

    let mut extractions = vec![
        extract_file("lib/types.rb", mixin),
        extract_file("lib/prod_greeter.rb", prod_impl),
        extract_file("spec/fake_greeter_spec.rb", test_impl),
        extract_file("lib/engine.rb", engine),
        extract_file("lib/context.rb", ctx),
        extract_file("lib/app.rb", app_src),
    ];
    // Ruby has no built-in parameter type syntax; attach a LocalBinding type
    // for `g` (as RBS/Sorbet type metadata would) so `g.greet` types as `Greeter`.
    if let Some(app_ext) = extractions.last_mut() {
        let greet_byte = app_ext
            .calls
            .iter()
            .find(|c| c.callee_name == "greet")
            .expect("expected g.greet call")
            .span
            .start_byte;
        app_ext.local_bindings.push(LocalBinding {
            name: "g".to_string(),
            scope: Some("lib/app.rb::run".to_string()),
            declared_type: Some("Greeter".to_string()),
            initializer: None,
            held_by: None,
            element_of: None,
            lambda_param_of: None,
            start_byte: greet_byte,
        });
        app_ext
            .local_bindings
            .sort_by(|a, b| (a.start_byte, &a.name).cmp(&(b.start_byte, &b.name)));
    }

    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let edges = resolver.resolve_all(&extractions).unwrap().edges;

    let app_edges = call_targets(&edges, "lib/app.rb");
    assert!(
        app_edges.contains(&("lib/types.rb::Greeter.greet".to_string(), "ReceiverType")),
        "expected direct Ruby mixin edge: {app_edges:?}"
    );
    assert!(
        app_edges.contains(&(
            "lib/prod_greeter.rb::ProdGreeter.greet".to_string(),
            "Dispatch"
        )),
        "expected Dispatch edge to Ruby mixin includer: {app_edges:?}"
    );
    assert!(
        !app_edges
            .iter()
            .any(|(t, _)| t.contains("FakeGreeter.greet")),
        "Ruby production caller must filter out test-only mixin includer: {app_edges:?}"
    );
    assert!(
        app_edges.contains(&(
            "lib/types.rb::ConcreteBase.helper".to_string(),
            "ReceiverType"
        )),
        "expected direct ReceiverType edge on Ruby concrete base: {app_edges:?}"
    );
    assert!(
        !app_edges
            .iter()
            .any(|(t, _)| t.contains("ConcreteSub.helper")),
        "Ruby concrete base class call must not fan out to subclass: {app_edges:?}"
    );
    assert!(
        app_edges.contains(&("lib/engine.rb::Engine.tick".to_string(), "ReceiverType")),
        "cross-file Ruby field chain must resolve to Engine.tick: {app_edges:?}"
    );
}

#[test]
fn structured_receiver_chains_resolve_mixed_constructor_field_method_chains_and_disambiguate_same_name(
) {
    // Java: mixed `new ServiceBuilder().client.getStore().save()` plus
    // same-named field `store` (StoreA) vs method `store()` (StoreB).
    let java_types = r#"
package com.example;

public class StoreA {
    public void save() {}
}

public class StoreB {
    public void save() {}
}

public class Client {
    public StoreB getStore() { return new StoreB(); }
}

public class ServiceBuilder {
    public Client client;
    public static ServiceBuilder create() { return new ServiceBuilder(); }
}

public class Service {
    public StoreA store;
    public StoreB store() { return new StoreB(); }
}
"#;
    let java_app = r#"
package com.example;

public class App {
    void run(Service service) {
        new ServiceBuilder().client.getStore().save();
        ServiceBuilder.create().client.getStore().save();
    }

    void disambiguateField(Service service) {
        service.store.save();
    }

    void disambiguateMethod(Service service) {
        service.store().save();
    }
}
"#;
    let (java_edges, _) = resolve(&[("src/Types.java", java_types), ("src/App.java", java_app)]);
    let edges_from = |edges: &[devmap_resolve::ResolvedEdge], caller: &str| -> Vec<String> {
        edges
            .iter()
            .filter(|e| e.source_symbol == caller)
            .map(|e| e.target_symbol.clone())
            .collect()
    };

    let run_targets = edges_from(&java_edges, "src/App.java::App.run");
    assert!(
        run_targets.contains(&"src/Types.java::StoreB.save".to_string()),
        "Java mixed constructor/field/method chain must resolve to StoreB.save: {run_targets:?}"
    );
    let field_targets = edges_from(&java_edges, "src/App.java::App.disambiguateField");
    assert!(
        field_targets.contains(&"src/Types.java::StoreA.save".to_string())
            && !field_targets.contains(&"src/Types.java::StoreB.save".to_string()),
        "Java field hop `service.store.save()` must resolve ONLY to StoreA.save: {field_targets:?}"
    );
    let method_targets = edges_from(&java_edges, "src/App.java::App.disambiguateMethod");
    assert!(
        method_targets.contains(&"src/Types.java::StoreB.save".to_string())
            && !method_targets.contains(&"src/Types.java::StoreA.save".to_string()),
        "Java method hop `service.store().save()` must resolve ONLY to StoreB.save: {method_targets:?}"
    );

    // C#: mixed constructor + field + method chain
    let cs_types = r#"
namespace Demo {
    public class Store {
        public void Save() {}
    }
    public class Client {
        public Store GetStore() { return new Store(); }
    }
    public class ServiceBuilder {
        public Client Client;
    }
}
"#;
    let cs_app = r#"
namespace Demo {
    public class App {
        public void Run() {
            new ServiceBuilder().Client.GetStore().Save();
        }
    }
}
"#;
    let (cs_edges, _) = resolve(&[("src/Types.cs", cs_types), ("src/App.cs", cs_app)]);
    let cs_targets = call_targets(&cs_edges, "src/App.cs");
    assert!(
        cs_targets.contains(&("src/Types.cs::Store.Save".to_string(), "ReceiverType")),
        "C# mixed constructor/field/method chain must resolve to Store.Save: {cs_targets:?}"
    );

    // Kotlin: mixed constructor + field + method chain
    let kt_src = r#"
class Store {
    fun save() {}
}
class Client {
    fun getStore(): Store = Store()
}
class ServiceBuilder {
    val client: Client = Client()
}
class App {
    fun run() {
        ServiceBuilder().client.getStore().save()
    }
}
"#;
    let (kt_edges, _) = resolve(&[("src/App.kt", kt_src)]);
    let kt_targets = call_targets(&kt_edges, "src/App.kt");
    assert!(
        kt_targets.contains(&("src/App.kt::Store.save".to_string(), "ReceiverType")),
        "Kotlin mixed constructor/field/method chain must resolve to Store.save: {kt_targets:?}"
    );

    // PHP: mixed `(new ServiceBuilder())->client->getStore()->save()` and
    // same-named property `$store` (StoreA) vs method `store()` (StoreB).
    let php_types = r#"<?php
class StoreA {
    public function save() {}
}
class StoreB {
    public function save() {}
}
class Client {
    public function getStore(): StoreB { return new StoreB(); }
}
class ServiceBuilder {
    public Client $client;
}
class Service {
    public StoreA $store;
    public function store(): StoreB { return new StoreB(); }
}
"#;
    let php_app = r#"<?php
class App {
    public function run() {
        (new ServiceBuilder())->client->getStore()->save();
    }
    public function disambiguateField(Service $service) {
        $service->store->save();
    }
    public function disambiguateMethod(Service $service) {
        $service->store()->save();
    }
}
"#;
    let (php_edges, _) = resolve(&[("src/Types.php", php_types), ("src/App.php", php_app)]);
    let php_run = edges_from(&php_edges, "src/App.php::App.run");
    assert!(
        php_run.contains(&"src/Types.php::StoreB.save".to_string()),
        "PHP mixed constructor/field/method chain must resolve to StoreB.save: {php_run:?}"
    );
    let php_field = edges_from(&php_edges, "src/App.php::App.disambiguateField");
    assert!(
        php_field.contains(&"src/Types.php::StoreA.save".to_string())
            && !php_field.contains(&"src/Types.php::StoreB.save".to_string()),
        "PHP field hop `$service->store->save()` must resolve ONLY to StoreA.save: {php_field:?}"
    );
    let php_method = edges_from(&php_edges, "src/App.php::App.disambiguateMethod");
    assert!(
        php_method.contains(&"src/Types.php::StoreB.save".to_string())
            && !php_method.contains(&"src/Types.php::StoreA.save".to_string()),
        "PHP method hop `$service->store()->save()` must resolve ONLY to StoreB.save: {php_method:?}"
    );

    // Ruby: `ServiceBuilder.new.client.store().save` and same-named `@store` vs `def store`
    let ruby_types = r#"
class StoreA
  def save
    1
  end
end

class StoreB
  def save
    2
  end
end

class Service
  def initialize
    @store = StoreA.new
  end

  def store
    StoreB.new
  end
end

class ServiceBuilder
  def initialize
    @client = Service.new
  end
end
"#;
    let ruby_app = r#"
def run_chain
  ServiceBuilder.new.client.store().save
end

def disambiguate_field
  svc = Service.new
  svc.store.save
end

def disambiguate_method
  svc = Service.new
  svc.store().save
end
"#;
    let mut ruby_extractions = vec![
        extract_file("lib/types.rb", ruby_types),
        extract_file("lib/app.rb", ruby_app),
    ];
    // Ruby has no built-in return-type syntax; attach RBS/Sorbet-style return_type on `Service.store`.
    if let Some(types_ext) = ruby_extractions.first_mut() {
        for sym in &mut types_ext.symbols {
            if sym.qualified_name == "lib/types.rb::Service.store" {
                sym.return_type = Some("StoreB".to_string());
            }
        }
    }
    let mut ruby_resolver = Resolver::new();
    ruby_resolver.index_extractions(&ruby_extractions);
    let ruby_edges = ruby_resolver.resolve_all(&ruby_extractions).unwrap().edges;

    let rb_chain = edges_from(&ruby_edges, "lib/app.rb::run_chain");
    assert!(
        rb_chain.contains(&"lib/types.rb::StoreB.save".to_string()),
        "Ruby mixed constructor/field/method chain must resolve to StoreB.save: {rb_chain:?}"
    );
    let rb_field = edges_from(&ruby_edges, "lib/app.rb::disambiguate_field");
    assert!(
        rb_field.contains(&"lib/types.rb::StoreA.save".to_string())
            && !rb_field.contains(&"lib/types.rb::StoreB.save".to_string()),
        "Ruby field hop `svc.store.save` must resolve ONLY to StoreA.save: {rb_field:?}"
    );
    let rb_method = edges_from(&ruby_edges, "lib/app.rb::disambiguate_method");
    assert!(
        rb_method.contains(&"lib/types.rb::StoreB.save".to_string())
            && !rb_method.contains(&"lib/types.rb::StoreA.save".to_string()),
        "Ruby method hop `svc.store().save` must resolve ONLY to StoreB.save: {rb_method:?}"
    );
}
