//! C# `using` directives and `namespace` scope extraction tests (`ft-b9d21ab4` C# slice).

use devmap_extract::extract_file;
use devmap_extract::model::{CSharpUsingKind, Extraction};

#[test]
fn csharp_using_directives_and_namespace_scopes_extract_all_forms_and_round_trip() {
    let src = concat!(
        "global using System;\n",
        "global using static System.Math;\n",
        "using MyApp.Core;\n",
        "using static MyApp.Util.Helpers;\n",
        "using Alias = MyApp.Services.Worker;\n",
        "namespace MyApp.Outer {\n",
        "    using InnerNs;\n",
        "    namespace Inner {\n",
        "        public class Runner {\n",
        "            public void Go() {}\n",
        "        }\n",
        "    }\n",
        "}\n",
    );
    let ext = extract_file("src/Runner.cs", src);
    assert!(
        ext.csharp_using_extracted,
        "C# extraction must stamp csharp_using_extracted = true"
    );

    // Extraction::imports records every using_directive.
    let specifiers: Vec<&str> = ext
        .imports
        .iter()
        .map(|i| i.module_specifier.as_str())
        .collect();
    for expected in [
        "System",
        "System.Math",
        "MyApp.Core",
        "MyApp.Util.Helpers",
        "MyApp.Services.Worker",
        "InnerNs",
    ] {
        assert!(
            specifiers.contains(&expected),
            "expected import specifier {expected:?} in {specifiers:?}"
        );
    }
    assert!(
        ext.imports
            .iter()
            .any(|i| i.module_specifier == "MyApp.Services.Worker"
                && i.alias.as_deref() == Some("Alias")),
        "alias using must populate ExtractedImport::alias: {:?}",
        ext.imports
    );
    assert!(
        ext.imports
            .iter()
            .any(|i| i.module_specifier == "MyApp.Util.Helpers"
                && i.imported_names == vec!["*".to_string()]),
        "using static must populate imported_names = [\"*\"]: {:?}",
        ext.imports
    );

    // Side table `csharp_usings` records kind, target, alias, and is_global.
    assert!(
        ext.csharp_usings
            .iter()
            .any(|u| u.kind == CSharpUsingKind::Namespace && u.target == "System" && u.is_global),
        "expected global using System: {:?}",
        ext.csharp_usings
    );
    assert!(
        ext.csharp_usings
            .iter()
            .any(|u| u.kind == CSharpUsingKind::Static && u.target == "System.Math" && u.is_global),
        "expected global using static System.Math: {:?}",
        ext.csharp_usings
    );
    assert!(
        ext.csharp_usings
            .iter()
            .any(|u| u.kind == CSharpUsingKind::Namespace
                && u.target == "MyApp.Core"
                && !u.is_global),
        "expected using MyApp.Core: {:?}",
        ext.csharp_usings
    );
    assert!(
        ext.csharp_usings
            .iter()
            .any(|u| u.kind == CSharpUsingKind::Static
                && u.target == "MyApp.Util.Helpers"
                && !u.is_global),
        "expected using static MyApp.Util.Helpers: {:?}",
        ext.csharp_usings
    );
    assert!(
        ext.csharp_usings
            .iter()
            .any(|u| u.kind == CSharpUsingKind::Alias
                && u.target == "MyApp.Services.Worker"
                && u.alias.as_deref() == Some("Alias")
                && !u.is_global),
        "expected using Alias = MyApp.Services.Worker: {:?}",
        ext.csharp_usings
    );

    // Nested `namespace MyApp.Outer { namespace Inner { ... } }` scopes.
    let ns_paths: Vec<&str> = ext
        .csharp_namespace_scopes
        .iter()
        .map(|s| s.path.as_str())
        .collect();
    assert!(
        ns_paths.contains(&"MyApp.Outer") && ns_paths.contains(&"MyApp.Outer.Inner"),
        "expected nested C# namespace scopes: {ns_paths:?}"
    );
    let runner_sym = ext
        .symbols
        .iter()
        .find(|s| s.name == "Runner")
        .expect("Runner class symbol");
    assert_eq!(
        ext.csharp_namespace_at(runner_sym.span.start_byte)
            .map(|s| s.path.as_str()),
        Some("MyApp.Outer.Inner"),
        "Runner must sit in innermost namespace MyApp.Outer.Inner"
    );

    // Durable store JSON round-trip preserves all C# fields cleanly.
    let json = serde_json::to_string(&ext).expect("serialize C# extraction");
    let reloaded: Extraction = serde_json::from_str(&json).expect("deserialize C# extraction");
    assert!(reloaded.csharp_using_extracted);
    assert_eq!(reloaded.csharp_usings, ext.csharp_usings);
    assert_eq!(
        reloaded.csharp_namespace_scopes,
        ext.csharp_namespace_scopes
    );

    // Pre-extraction JSON (without C# fields) defaults `csharp_using_extracted` to `false`.
    let mut val: serde_json::Value = serde_json::from_str(&json).expect("parse json value");
    let obj = val.as_object_mut().expect("object");
    obj.remove("csharp_usings");
    obj.remove("csharp_namespace_scopes");
    obj.remove("csharp_using_extracted");
    let pre: Extraction = serde_json::from_value(val).expect("deserialize pre-extraction payload");
    assert!(!pre.csharp_using_extracted);
    assert!(pre.csharp_usings.is_empty());
    assert!(pre.csharp_namespace_scopes.is_empty());
}

#[test]
fn csharp_file_scoped_namespace_covers_entire_file_tail() {
    let src = concat!(
        "using MyApp.Helpers;\n",
        "namespace MyApp.Api;\n",
        "public class Controller {\n",
        "    public void Handle() {}\n",
        "}\n",
    );
    let ext = extract_file("src/Controller.cs", src);
    assert!(ext.csharp_using_extracted);
    assert_eq!(ext.csharp_namespace_scopes.len(), 1);
    assert_eq!(ext.csharp_namespace_scopes[0].path, "MyApp.Api");

    let ctrl = ext
        .symbols
        .iter()
        .find(|s| s.name == "Controller")
        .expect("Controller symbol");
    assert_eq!(
        ext.csharp_namespace_at(ctrl.span.start_byte)
            .map(|s| s.path.as_str()),
        Some("MyApp.Api"),
        "file-scoped namespace must enclose declarations after `namespace MyApp.Api;`"
    );

    // Non-C# files keep `csharp_using_extracted == false`.
    let java_ext = extract_file("Main.java", "class Main {}\n");
    assert!(!java_ext.csharp_using_extracted);
    assert!(java_ext.csharp_usings.is_empty());
}

#[test]
fn csharp_bindings_extract_fields_properties_params_locals_foreach_and_patterns() {
    let src = concat!(
        "namespace Shop {\n",
        "    public class Service {\n",
        "        private readonly OrderRepo _repo;\n",
        "        public Billing.InvoiceClient Client { get; set; }\n",
        "        public Task<Order> Process(Customer buyer, object payload) {\n",
        "            Order explicitLocal = buyer.Latest();\n",
        "            var inferredLocal = buyer.Latest();\n",
        "            foreach (LineItem item in explicitLocal.Items) {\n",
        "                item.Validate();\n",
        "            }\n",
        "            if (payload is Discount coupon) {\n",
        "                coupon.Apply();\n",
        "            }\n",
        "            return _repo.FindAsync();\n",
        "        }\n",
        "    }\n",
        "}\n",
    );
    let ext = extract_file("Shop/Service.cs", src);

    let field_names: Vec<(&str, &str)> = ext
        .references
        .iter()
        .filter(|r| {
            r.kind == devmap_extract::model::ReferenceKind::Type
                && r.enclosing_symbol.as_deref() == Some("Shop/Service.cs::Service")
        })
        .filter_map(|r| Some((r.assigned_to.as_deref()?, r.name.as_str())))
        .collect();
    assert!(
        field_names.contains(&("_repo", "OrderRepo")),
        "expected field_declaration `_repo: OrderRepo` on Service, got: {field_names:?}"
    );
    assert!(
        field_names.contains(&("Client", "InvoiceClient")),
        "expected property_declaration `Client: InvoiceClient` (from Billing.InvoiceClient) on Service, got: {field_names:?}"
    );

    let method_locals: Vec<(&str, &str)> = ext
        .references
        .iter()
        .filter(|r| {
            r.kind == devmap_extract::model::ReferenceKind::Type
                && r.enclosing_symbol.as_deref() == Some("Shop/Service.cs::Service.Process")
        })
        .filter_map(|r| Some((r.assigned_to.as_deref()?, r.name.as_str())))
        .collect();
    assert!(
        method_locals.contains(&("buyer", "Customer")),
        "expected parameter `buyer: Customer`, got: {method_locals:?}"
    );
    assert!(
        method_locals.contains(&("explicitLocal", "Order")),
        "expected typed local `explicitLocal: Order`, got: {method_locals:?}"
    );
    assert!(
        !method_locals
            .iter()
            .any(|(name, ty)| *name == "inferredLocal" && *ty == "var"),
        "`var` must not be recorded as a nominal type_name: {method_locals:?}"
    );
    assert!(
        method_locals.contains(&("item", "LineItem")),
        "expected foreach binding `item: LineItem`, got: {method_locals:?}"
    );
    assert!(
        method_locals.contains(&("coupon", "Discount")),
        "expected declaration_pattern binding `coupon: Discount`, got: {method_locals:?}"
    );

    let process_sym = ext
        .symbols
        .iter()
        .find(|s| s.qualified_name == "Shop/Service.cs::Service.Process")
        .expect("Service.Process symbol");
    assert_eq!(
        process_sym.return_type.as_deref(),
        Some("Task<Order>"),
        "expected written return_type Task<Order> on method_declaration"
    );
}

#[test]
fn csharp_scope_locals_match_emitted_symbols_for_struct_record_record_struct_and_interface() {
    let src = concat!(
        "namespace Shapes {\n",
        "    public struct Box {\n",
        "        public void Measure(Ruler r) { r.Check(); }\n",
        "    }\n",
        "    public record OrderHandler(OrderRepo repo) {\n",
        "        public void Run(Customer c) { c.Notify(); }\n",
        "    }\n",
        "    public record struct Point(int X) {\n",
        "        public void Plot(Canvas canvas) { canvas.Draw(); }\n",
        "    }\n",
        "    public interface IRunner {\n",
        "        void Execute(Job job) { job.Start(); }\n",
        "    }\n",
        "}\n",
    );
    let ext = extract_file("Shapes/All.cs", src);
    let sym_ids: std::collections::HashSet<&str> = ext
        .symbols
        .iter()
        .map(|s| s.qualified_name.as_str())
        .collect();

    for (expected_scope, expected_param, expected_ty) in [
        ("Shapes/All.cs::Box.Measure", "r", "Ruler"),
        ("Shapes/All.cs::OrderHandler.Run", "c", "Customer"),
        ("Shapes/All.cs::Point.Plot", "canvas", "Canvas"),
        ("Shapes/All.cs::IRunner.Execute", "job", "Job"),
    ] {
        assert!(
            sym_ids.contains(expected_scope),
            "expected emitted symbol {expected_scope} in {sym_ids:?}"
        );
        assert!(
            ext.scope_locals
                .iter()
                .any(|(scope, name)| scope == expected_scope && name == expected_param),
            "expected ({expected_scope}, {expected_param}) in scope_locals, got: {:?}",
            ext.scope_locals
        );
        assert!(
            ext.local_bindings.iter().any(|b| {
                b.scope.as_deref() == Some(expected_scope)
                    && b.name == expected_param
                    && b.declared_type.as_deref() == Some(expected_ty)
            }),
            "expected ({expected_param}: {expected_ty}) in {expected_scope}, got: {:?}",
            ext.local_bindings
        );
    }

    assert!(
        ext.references.iter().any(|r| {
            r.kind == devmap_extract::model::ReferenceKind::Type
                && r.enclosing_symbol.as_deref() == Some("Shapes/All.cs::OrderHandler")
                && r.assigned_to.as_deref() == Some("repo")
                && r.name == "OrderRepo"
        }),
        "record primary constructor parameter must emit a Type reference on enclosing record type: {:?}",
        ext.references
    );
}

#[test]
fn csharp_project_discovery_and_association_round_trip() {
    let root = std::env::temp_dir().join(format!("devmap_csproj_test_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("ProjectA/Nested")).unwrap();
    std::fs::create_dir_all(root.join("ProjectB")).unwrap();

    std::fs::write(
        root.join("ProjectA/ProjectA.csproj"),
        r#"<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup>
    <ImplicitUsings>enable</ImplicitUsings>
  </PropertyGroup>
  <ItemGroup>
    <Using Include="ProjectA.Shared" />
  </ItemGroup>
</Project>"#,
    )
    .unwrap();
    std::fs::write(
        root.join("ProjectB/ProjectB.csproj"),
        r#"<Project Sdk="Microsoft.NET.Sdk"></Project>"#,
    )
    .unwrap();

    let manifests = devmap_extract::collect_project_manifests(&root).expect("collect manifests");
    let _ = std::fs::remove_dir_all(&root);

    assert_eq!(manifests.csharp_projects.len(), 2);
    assert!(manifests
        .csharp_projects
        .iter()
        .any(|p| p.dir == "ProjectA" && p.implicit_usings));
    assert!(manifests
        .csharp_projects
        .iter()
        .any(|p| p.dir == "ProjectB" && !p.implicit_usings));

    let mut exts = vec![
        extract_file("ProjectA/Nested/A.cs", "public class A {}\n"),
        extract_file("ProjectB/B.cs", "public class B {}\n"),
        extract_file("Root.cs", "public class Root {}\n"),
    ];
    devmap_extract::associate_csharp_projects(&mut exts, &manifests.csharp_projects);

    assert_eq!(exts[0].csharp_project_root.as_deref(), Some("ProjectA"));
    assert_eq!(exts[1].csharp_project_root.as_deref(), Some("ProjectB"));
    assert_eq!(exts[2].csharp_project_root, None);

    // JSON round-trip preserves csharp_project_root; pre-upgrade payload defaults to None.
    let json = serde_json::to_string(&exts[0]).expect("serialize");
    let reloaded: Extraction = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(reloaded.csharp_project_root.as_deref(), Some("ProjectA"));

    let mut val: serde_json::Value = serde_json::from_str(&json).expect("parse");
    val.as_object_mut().unwrap().remove("csharp_project_root");
    let pre_upgrade: Extraction = serde_json::from_value(val).expect("deserialize pre-upgrade");
    assert_eq!(pre_upgrade.csharp_project_root, None);
}
