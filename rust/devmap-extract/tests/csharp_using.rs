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
