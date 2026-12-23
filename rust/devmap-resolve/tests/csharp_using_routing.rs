//! C# `using` routing tests (`ft-b9d21ab4` C# slice).
//!
//! Pins every C# rule in `docs/devmap/design/cstyle-import-using-lookup-rules.md` §11.3:
//! - External `using static Ext.Util;` blocks `UniqueGlobal 0.9` binding to an
//!   in-repo namesake and records `UnresolvedClass::External`.
//! - In-repo `using static MyNs.Util;` resolves bare static calls via
//!   `ImportScoped`, abstains on ambiguity, and yields to enclosing-class members.
//! - In-repo `using MyNs;` + enclosing namespace preference resolves types,
//!   constructors, and qualified static calls cleanly across competing namespaces.
//! - `using Alias = MyNs.Target;` resolves `Alias.<member>()`, `new Alias()`,
//!   and `Alias` type refs (and external aliases fail closed to `External`).
//! - `global using` and pre-extraction payloads (`!csharp_using_extracted`)
//!   fail closed cleanly to `Unmodelled` with exact ledger reasons.
//! - Durable JSON round-trip preserves identical C# resolution output.

use devmap_extract::extract_file;
use devmap_extract::model::{EdgeKind, Extraction};
use devmap_resolve::{
    Resolution, ResolutionResult, Resolver, UnresolvedClass, UnresolvedReference,
};

fn resolve_extractions(exts: &[Extraction]) -> ResolutionResult {
    let mut resolver = Resolver::new();
    resolver.index_extractions(exts);
    resolver.resolve_all(exts).expect("resolve")
}

fn resolve(files: &[(&str, &str)]) -> ResolutionResult {
    let exts: Vec<Extraction> = files.iter().map(|(p, s)| extract_file(p, s)).collect();
    resolve_extractions(&exts)
}

fn calls_from(res: &ResolutionResult, file: &str) -> Vec<(String, String, String)> {
    let mut out: Vec<_> = res
        .edges
        .iter()
        .filter(|e| e.edge_kind == EdgeKind::Calls && e.source_file == file)
        .map(|e| {
            (
                e.source_symbol.clone(),
                e.target_symbol.clone(),
                e.resolution
                    .as_ref()
                    .map(|r| r.kind().label().to_string())
                    .unwrap_or_default(),
            )
        })
        .collect();
    out.sort();
    out
}

fn type_refs_from(res: &ResolutionResult, file: &str) -> Vec<(String, String, String)> {
    let mut out: Vec<_> = res
        .edges
        .iter()
        .filter(|e| e.edge_kind == EdgeKind::References && e.source_file == file)
        .map(|e| {
            (
                e.target_file.clone(),
                e.target_symbol.clone(),
                e.resolution
                    .as_ref()
                    .map(|r| r.kind().label().to_string())
                    .unwrap_or_default(),
            )
        })
        .collect();
    out.sort();
    out
}

fn unresolved_from<'a>(
    res: &'a ResolutionResult,
    file: &str,
    name: &str,
) -> Vec<&'a UnresolvedReference> {
    res.unresolved
        .iter()
        .filter(|u| u.source_file == file && u.callee_name == name)
        .collect()
}

#[test]
fn external_using_static_blocks_unique_global_to_in_repo_namesake() {
    let other_cs = concat!(
        "namespace OtherNs {\n",
        "    public static class OtherUtil {\n",
        "        public static int Compute(int x) { return x + 1; }\n",
        "    }\n",
        "}\n",
    );
    let app_cs = concat!(
        "using static Ext.Util;\n",
        "namespace App {\n",
        "    public class Consumer {\n",
        "        public int Run() { return Compute(42); }\n",
        "    }\n",
        "}\n",
    );
    let res = resolve(&[
        ("Other/OtherUtil.cs", other_cs),
        ("App/Consumer.cs", app_cs),
    ]);

    assert!(
        calls_from(&res, "App/Consumer.cs").is_empty(),
        "external `using static Ext.Util;` must NOT bind UniqueGlobal to OtherNs.OtherUtil.Compute: {:?}",
        calls_from(&res, "App/Consumer.cs")
    );
    let rows = unresolved_from(&res, "App/Consumer.cs", "Compute");
    assert_eq!(
        rows.len(),
        1,
        "expected 1 unresolved row for Compute: {rows:?}"
    );
    assert_eq!(
        rows[0].class,
        UnresolvedClass::External {
            module: "Ext.Util".to_string()
        }
    );
    match rows[0].resolution.as_ref() {
        Resolution::Unresolved { reason } => {
            assert!(
                reason.contains("Ext.Util") && reason.contains("using static"),
                "expected exact external using static reason, got: {reason}"
            );
        }
        other => panic!("expected Resolution::Unresolved, got {other:?}"),
    }
}

#[test]
fn in_repo_using_static_resolves_bare_calls_and_abstains_on_ambiguity() {
    let util_a = concat!(
        "namespace MyNs;\n",
        "public static class Util {\n",
        "    public static int Mix(int x) { return x * 2; }\n",
        "    public static int Shared() { return 1; }\n",
        "}\n",
    );
    let util_b = concat!(
        "namespace OtherNs {\n",
        "    public static class UtilB {\n",
        "        public static int Shared() { return 2; }\n",
        "    }\n",
        "}\n",
    );
    let unique_caller = concat!(
        "using static MyNs.Util;\n",
        "namespace App {\n",
        "    public class UniqueCaller {\n",
        "        public int Go() { return Mix(5); }\n",
        "    }\n",
        "}\n",
    );
    let ambig_caller = concat!(
        "using static MyNs.Util;\n",
        "using static OtherNs.UtilB;\n",
        "namespace App {\n",
        "    public class AmbigCaller {\n",
        "        public int Go() { return Shared(); }\n",
        "    }\n",
        "}\n",
    );
    let shadow_caller = concat!(
        "using static MyNs.Util;\n",
        "namespace App {\n",
        "    public class ShadowCaller {\n",
        "        public int Mix(int x) { return x; }\n",
        "        public int Go() { return Mix(9); }\n",
        "    }\n",
        "}\n",
    );

    let res = resolve(&[
        ("MyNs/Util.cs", util_a),
        ("OtherNs/UtilB.cs", util_b),
        ("App/UniqueCaller.cs", unique_caller),
        ("App/AmbigCaller.cs", ambig_caller),
        ("App/ShadowCaller.cs", shadow_caller),
    ]);

    assert_eq!(
        calls_from(&res, "App/UniqueCaller.cs"),
        vec![(
            "App/UniqueCaller.cs::UniqueCaller.Go".to_string(),
            "MyNs/Util.cs::Util.Mix".to_string(),
            "ImportScoped".to_string(),
        )],
        "in-repo `using static MyNs.Util;` must resolve bare `Mix` to `MyNs/Util.cs::Util.Mix`"
    );

    assert!(
        calls_from(&res, "App/AmbigCaller.cs").is_empty(),
        "ambiguous in-repo `using static` call must abstain: {:?}",
        calls_from(&res, "App/AmbigCaller.cs")
    );
    let ambig_rows = unresolved_from(&res, "App/AmbigCaller.cs", "Shared");
    assert_eq!(ambig_rows.len(), 1);
    assert_eq!(ambig_rows[0].class, UnresolvedClass::Unresolved);
    match ambig_rows[0].resolution.as_ref() {
        Resolution::Unresolved { reason } => {
            assert!(
                reason.contains("ambiguous") && reason.contains("using static"),
                "expected ambiguous using static reason, got: {reason}"
            );
        }
        other => panic!("expected Resolution::Unresolved, got {other:?}"),
    }

    assert_eq!(
        calls_from(&res, "App/ShadowCaller.cs"),
        vec![(
            "App/ShadowCaller.cs::ShadowCaller.Go".to_string(),
            "App/ShadowCaller.cs::ShadowCaller.Mix".to_string(),
            "SameFile".to_string(),
        )],
        "enclosing class member must still hide `using static`"
    );
}

#[test]
fn using_namespace_and_enclosing_namespace_preference_disambiguate_types_and_calls() {
    let alpha_worker = concat!(
        "namespace Alpha {\n",
        "    public class Worker {\n",
        "        public static int Run() { return 1; }\n",
        "    }\n",
        "}\n",
    );
    let beta_worker = concat!(
        "namespace Beta {\n",
        "    public class Worker {\n",
        "        public static int Run() { return 2; }\n",
        "    }\n",
        "}\n",
    );
    // Same-namespace preference: sits inside `namespace Alpha`, even with `using Beta;`!
    let same_ns_user = concat!(
        "using Beta;\n",
        "namespace Alpha {\n",
        "    public class SameNsUser {\n",
        "        public Worker Field;\n",
        "        public int Go() { return Worker.Run(); }\n",
        "    }\n",
        "}\n",
    );
    // Explicit `using Beta;` inside an unrelated namespace `App`.
    let using_beta_user = concat!(
        "using Beta;\n",
        "namespace App {\n",
        "    public class BetaUser {\n",
        "        public Worker Field;\n",
        "        public int Go() { return Worker.Run(); }\n",
        "    }\n",
        "}\n",
    );
    // Ambiguous `using Alpha; using Beta;` in `App` abstains honestly.
    let ambig_ns_user = concat!(
        "using Alpha;\n",
        "using Beta;\n",
        "namespace App {\n",
        "    public class AmbigNsUser {\n",
        "        public Worker Field;\n",
        "        public int Go() { return Worker.Run(); }\n",
        "    }\n",
        "}\n",
    );

    let res = resolve(&[
        ("Alpha/Worker.cs", alpha_worker),
        ("Beta/Worker.cs", beta_worker),
        ("Alpha/SameNsUser.cs", same_ns_user),
        ("App/BetaUser.cs", using_beta_user),
        ("App/AmbigNsUser.cs", ambig_ns_user),
    ]);

    assert_eq!(
        calls_from(&res, "Alpha/SameNsUser.cs"),
        vec![(
            "Alpha/SameNsUser.cs::SameNsUser.Go".to_string(),
            "Alpha/Worker.cs::Worker.Run".to_string(),
            "SamePackage".to_string(),
        )],
        "enclosing namespace Alpha must win over `using Beta;`"
    );
    assert!(
        type_refs_from(&res, "Alpha/SameNsUser.cs")
            .iter()
            .any(|(f, s, r)| f == "Alpha/Worker.cs"
                && s == "Alpha/Worker.cs::Alpha.Worker"
                && r == "SamePackage"),
        "enclosing namespace Alpha must bind Worker type ref at SamePackage: {:?}",
        type_refs_from(&res, "Alpha/SameNsUser.cs")
    );

    assert_eq!(
        calls_from(&res, "App/BetaUser.cs"),
        vec![(
            "App/BetaUser.cs::BetaUser.Go".to_string(),
            "Beta/Worker.cs::Worker.Run".to_string(),
            "ImportScoped".to_string(),
        )],
        "`using Beta;` must bind Worker.Run() to Beta/Worker.cs"
    );
    assert!(
        type_refs_from(&res, "App/BetaUser.cs")
            .iter()
            .any(|(f, s, r)| f == "Beta/Worker.cs"
                && s == "Beta/Worker.cs::Beta.Worker"
                && r == "ImportScoped"),
        "`using Beta;` must bind Worker type ref at ImportScoped: {:?}",
        type_refs_from(&res, "App/BetaUser.cs")
    );

    assert!(
        calls_from(&res, "App/AmbigNsUser.cs").is_empty(),
        "ambiguous `using Alpha; using Beta;` must abstain on Worker.Run()"
    );
    assert!(
        type_refs_from(&res, "App/AmbigNsUser.cs").is_empty(),
        "ambiguous `using Alpha; using Beta;` must abstain on Worker type ref"
    );
}

#[test]
fn using_alias_resolves_in_repo_members_and_blocks_external_aliases() {
    let target_cs = concat!(
        "namespace MyNs {\n",
        "    public class Target {\n",
        "        public static int Ping() { return 7; }\n",
        "    }\n",
        "}\n",
    );
    let decoy_cs = concat!(
        "namespace Decoy {\n",
        "    public class ExtTarget {\n",
        "        public static int RemoteOp() { return 99; }\n",
        "    }\n",
        "}\n",
    );
    let caller_cs = concat!(
        "using Alias = MyNs.Target;\n",
        "using ExtAlias = External.Lib.Target;\n",
        "namespace App {\n",
        "    public class Caller {\n",
        "        public Alias Field;\n",
        "        public int Go() {\n",
        "            var t = new Alias();\n",
        "            return Alias.Ping() + ExtAlias.RemoteOp();\n",
        "        }\n",
        "    }\n",
        "}\n",
    );

    let res = resolve(&[
        ("MyNs/Target.cs", target_cs),
        ("Decoy/ExtTarget.cs", decoy_cs),
        ("App/Caller.cs", caller_cs),
    ]);

    let caller_calls = calls_from(&res, "App/Caller.cs");
    assert!(
        caller_calls.iter().any(|(src, dst, kind)| {
            src == "App/Caller.cs::Caller.Go"
                && dst == "MyNs/Target.cs::Target.Ping"
                && kind == "ImportScoped"
        }),
        "`Alias.Ping()` must resolve to MyNs.Target.Ping via ImportScoped: {caller_calls:?}"
    );
    assert!(
        caller_calls.iter().any(|(src, dst, kind)| {
            src == "App/Caller.cs::Caller.Go"
                && dst == "MyNs/Target.cs::MyNs.Target"
                && kind == "ImportScoped"
        }),
        "`new Alias()` must resolve to MyNs.Target via ImportScoped: {caller_calls:?}"
    );
    assert!(
        !caller_calls.iter().any(|(_, dst, _)| dst.contains("Decoy")),
        "external alias `ExtAlias.RemoteOp()` must NEVER bind to Decoy: {caller_calls:?}"
    );
    let ext_rows = unresolved_from(&res, "App/Caller.cs", "RemoteOp");
    assert_eq!(ext_rows.len(), 1);
    assert_eq!(
        ext_rows[0].class,
        UnresolvedClass::External {
            module: "External.Lib.Target".to_string()
        }
    );
    assert!(
        type_refs_from(&res, "App/Caller.cs")
            .iter()
            .any(|(f, s, r)| f == "MyNs/Target.cs"
                && s == "MyNs/Target.cs::MyNs.Target"
                && r == "ImportScoped"),
        "type reference `Alias` must resolve to MyNs.Target via ImportScoped: {:?}",
        type_refs_from(&res, "App/Caller.cs")
    );
}

#[test]
fn global_using_and_pre_extraction_payloads_fail_closed_to_unmodelled() {
    let other_cs = concat!(
        "namespace Other {\n",
        "    public static class OtherUtil {\n",
        "        public static int UniqueHelper() { return 1; }\n",
        "    }\n",
        "}\n",
    );
    // 1. Cross-file `global using static External.GlobalTools;` is modeled as
    //    an external project-scoped global using, blocking UniqueGlobal 0.9
    //    fallback cleanly with an External reason.
    let global_usings_cs = "global using static External.GlobalTools;\n";
    let app_cs = concat!(
        "namespace App {\n",
        "    public class Runner {\n",
        "        public int Go() { return UniqueHelper(); }\n",
        "    }\n",
        "}\n",
    );
    let global_res = resolve(&[
        ("GlobalUsings.cs", global_usings_cs),
        ("Other/OtherUtil.cs", other_cs),
        ("App/Runner.cs", app_cs),
    ]);
    assert!(
        calls_from(&global_res, "App/Runner.cs").is_empty(),
        "`global using static External.GlobalTools;` must block UniqueGlobal: {:?}",
        calls_from(&global_res, "App/Runner.cs")
    );
    let g_rows = unresolved_from(&global_res, "App/Runner.cs", "UniqueHelper");
    assert_eq!(g_rows.len(), 1);
    match g_rows[0].resolution.as_ref() {
        Resolution::Unresolved { reason } => {
            assert!(
                reason.contains("External.GlobalTools") && reason.contains("external"),
                "expected external global-using reason blocking UniqueGlobal, got: {reason}"
            );
        }
        other => panic!("expected Resolution::Unresolved, got {other:?}"),
    }

    // 2. Pre-extraction payload (`csharp_using_extracted == false`) fails closed.
    let mut pre_app = extract_file("App/Runner.cs", app_cs);
    pre_app.csharp_usings.clear();
    pre_app.csharp_namespace_scopes.clear();
    pre_app.csharp_using_extracted = false;
    let other_ext = extract_file("Other/OtherUtil.cs", other_cs);
    let pre_res = resolve_extractions(&[other_ext, pre_app]);
    assert!(
        calls_from(&pre_res, "App/Runner.cs").is_empty(),
        "pre-extraction C# payload must fail closed instead of binding UniqueGlobal: {:?}",
        calls_from(&pre_res, "App/Runner.cs")
    );
    let pre_rows = unresolved_from(&pre_res, "App/Runner.cs", "UniqueHelper");
    assert_eq!(pre_rows.len(), 1);
    match pre_rows[0].resolution.as_ref() {
        Resolution::Unresolved { reason } => {
            assert!(
                reason.contains("pre-extraction"),
                "expected exact pre-extraction reason, got: {reason}"
            );
        }
        other => panic!("expected Resolution::Unresolved, got {other:?}"),
    }
}

#[test]
fn csharp_using_round_trips_through_store_json_identically() {
    let util_cs = concat!(
        "namespace MyNs {\n",
        "    public static class Util {\n",
        "        public static int Add(int a, int b) { return a + b; }\n",
        "    }\n",
        "}\n",
    );
    let caller_cs = concat!(
        "using static MyNs.Util;\n",
        "namespace App {\n",
        "    public class Main {\n",
        "        public int Go() { return Add(1, 2); }\n",
        "    }\n",
        "}\n",
    );
    let fresh = vec![
        extract_file("MyNs/Util.cs", util_cs),
        extract_file("App/Main.cs", caller_cs),
    ];
    let reloaded: Vec<Extraction> = fresh
        .iter()
        .map(|ext| {
            let json = serde_json::to_string(ext).expect("serialize");
            serde_json::from_str(&json).expect("deserialize")
        })
        .collect();
    assert!(reloaded[0].csharp_using_extracted);
    assert!(reloaded[1].csharp_using_extracted);

    let fresh_res = resolve_extractions(&fresh);
    let reloaded_res = resolve_extractions(&reloaded);
    assert_eq!(
        calls_from(&fresh_res, "App/Main.cs"),
        calls_from(&reloaded_res, "App/Main.cs")
    );
    assert_eq!(
        calls_from(&reloaded_res, "App/Main.cs"),
        vec![(
            "App/Main.cs::Main.Go".to_string(),
            "MyNs/Util.cs::Util.Add".to_string(),
            "ImportScoped".to_string(),
        )]
    );
}

fn resolve_with_projects(files: &[(&str, &str)], csprojs: &[(&str, &str)]) -> ResolutionResult {
    let projects: Vec<devmap_extract::CSharpProjectManifest> = csprojs
        .iter()
        .map(|(path, xml)| devmap_extract::parse_csproj(path, xml))
        .collect();
    let mut exts: Vec<Extraction> = files.iter().map(|(p, s)| extract_file(p, s)).collect();
    devmap_extract::associate_csharp_projects(&mut exts, &projects);
    let mut resolver = Resolver::new();
    resolver.index_project_manifests(&devmap_extract::ProjectManifests {
        csharp_projects: projects,
        ..Default::default()
    });
    resolver.index_extractions(&exts);
    resolver.resolve_all(&exts).expect("resolve")
}

#[test]
fn global_using_is_isolated_to_owning_csproj_project() {
    let shared_cs = concat!(
        "namespace SharedA {\n",
        "    public class Widget {\n",
        "        public Widget() {}\n",
        "    }\n",
        "    public static class MathOps {\n",
        "        public static int Double(int x) { return x * 2; }\n",
        "    }\n",
        "}\n",
    );
    let global_a = concat!(
        "global using SharedA;\n",
        "global using static SharedA.MathOps;\n",
    );
    let service_a = concat!(
        "namespace ProjectA {\n",
        "    public class ServiceA {\n",
        "        public int Run() {\n",
        "            Widget w = new Widget();\n",
        "            return Double(21);\n",
        "        }\n",
        "    }\n",
        "}\n",
    );
    let service_b = concat!(
        "namespace ProjectB {\n",
        "    public class ServiceB {\n",
        "        public int Run() {\n",
        "            Widget w = new Widget();\n",
        "            return Double(21);\n",
        "        }\n",
        "    }\n",
        "}\n",
    );

    let res = resolve_with_projects(
        &[
            ("ProjectA/Shared.cs", shared_cs),
            ("ProjectA/GlobalUsings.cs", global_a),
            ("ProjectA/ServiceA.cs", service_a),
            ("ProjectB/ServiceB.cs", service_b),
        ],
        &[
            (
                "ProjectA/ProjectA.csproj",
                r#"<Project Sdk="Microsoft.NET.Sdk"></Project>"#,
            ),
            (
                "ProjectB/ProjectB.csproj",
                r#"<Project Sdk="Microsoft.NET.Sdk"></Project>"#,
            ),
        ],
    );

    let calls_a = calls_from(&res, "ProjectA/ServiceA.cs");
    assert!(
        calls_a.iter().any(|(src, dst, kind)| {
            src == "ProjectA/ServiceA.cs::ServiceA.Run"
                && dst == "ProjectA/Shared.cs::MathOps.Double"
                && kind == "ImportScoped"
        }),
        "ProjectA must resolve global using static SharedA.MathOps.Double: {calls_a:?}"
    );
    assert!(
        type_refs_from(&res, "ProjectA/ServiceA.cs")
            .iter()
            .any(|(f, sym, kind)| {
                f == "ProjectA/Shared.cs"
                    && sym == "ProjectA/Shared.cs::SharedA.Widget"
                    && kind == "ImportScoped"
            }),
        "ProjectA must resolve bare Widget via global using SharedA: {:?}",
        type_refs_from(&res, "ProjectA/ServiceA.cs")
    );

    let calls_b = calls_from(&res, "ProjectB/ServiceB.cs");
    assert!(
        !calls_b
            .iter()
            .any(|(_, dst, kind)| dst == "ProjectA/Shared.cs::MathOps.Double"
                && kind == "ImportScoped"),
        "ProjectB must NOT inherit ProjectA's global usings: {calls_b:?}"
    );
    assert!(
        !type_refs_from(&res, "ProjectB/ServiceB.cs")
            .iter()
            .any(|(_, sym, kind)| sym == "ProjectA/Shared.cs::SharedA.Widget"
                && kind == "ImportScoped"),
        "ProjectB must NOT inherit ProjectA's global using SharedA for Widget: {:?}",
        type_refs_from(&res, "ProjectB/ServiceB.cs")
    );
}

#[test]
fn csproj_using_and_implicit_usings_resolve_and_block_external_collisions() {
    let domain_cs = concat!(
        "namespace Domain {\n",
        "    public class Invoice {}\n",
        "    public static class Calc {\n",
        "        public static int Total() { return 10; }\n",
        "    }\n",
        "}\n",
    );
    let decoy_cs = concat!(
        "namespace Decoy {\n",
        "    public class ExternalOnly {}\n",
        "    public static class DecoyTools {\n",
        "        public static int ExternalHelper() { return 0; }\n",
        "    }\n",
        "}\n",
    );
    let app_cs = concat!(
        "namespace App {\n",
        "    public class Billing {\n",
        "        public int Compute(Inv invoice, ExternalOnly ext) {\n",
        "            return Total() + ExternalHelper();\n",
        "        }\n",
        "    }\n",
        "}\n",
    );
    let csproj = r#"<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup>
    <ImplicitUsings>enable</ImplicitUsings>
  </PropertyGroup>
  <ItemGroup>
    <Using Include="Domain.Invoice" Alias="Inv" />
    <Using Include="Domain.Calc" Static="true" />
    <Using Include="External.Tools" Static="true" />
  </ItemGroup>
</Project>"#;

    let res = resolve_with_projects(
        &[
            ("App/Domain.cs", domain_cs),
            ("Decoy/Decoy.cs", decoy_cs),
            ("App/Billing.cs", app_cs),
        ],
        &[("App/App.csproj", csproj)],
    );

    let calls = calls_from(&res, "App/Billing.cs");
    assert!(
        calls
            .iter()
            .any(|(_, dst, kind)| { dst == "App/Domain.cs::Calc.Total" && kind == "ImportScoped" }),
        "csproj <Using Static=\"true\" /> must resolve Total(): {calls:?}"
    );
    assert!(
        !calls
            .iter()
            .any(|(_, dst, _)| dst == "Decoy/Decoy.cs::DecoyTools.ExternalHelper"),
        "external csproj <Using Static=\"true\" /> must block UniqueGlobal to DecoyTools.ExternalHelper: {calls:?}"
    );
    let helper_unres = unresolved_from(&res, "App/Billing.cs", "ExternalHelper");
    assert_eq!(helper_unres.len(), 1);
    assert_eq!(
        helper_unres[0].class,
        UnresolvedClass::External {
            module: "External.Tools".to_string()
        }
    );

    let type_refs = type_refs_from(&res, "App/Billing.cs");
    assert!(
        type_refs.iter().any(|(_, sym, kind)| {
            sym == "App/Domain.cs::Domain.Invoice" && kind == "ImportScoped"
        }),
        "csproj <Using Alias=\"Inv\" /> must resolve Inv to Domain.Invoice: {type_refs:?}"
    );
    assert!(
        !type_refs
            .iter()
            .any(|(_, sym, _)| sym == "Decoy/Decoy.cs::Decoy.ExternalOnly"),
        "ImplicitUsings (System.*) must block UniqueGlobal to Decoy.ExternalOnly: {type_refs:?}"
    );
}

#[test]
fn csproj_malformed_xml_and_dynamic_msbuild_fail_closed_only_in_owning_project() {
    let other_cs = concat!(
        "namespace Other {\n",
        "    public static class OtherUtil {\n",
        "        public static int UniqueFn() { return 1; }\n",
        "    }\n",
        "}\n",
    );
    let healthy_shared = concat!(
        "namespace HealthyNs {\n",
        "    public static class Tools {\n",
        "        public static int HealthyFn() { return 2; }\n",
        "    }\n",
        "}\n",
    );
    let caller = concat!(
        "namespace Caller {\n",
        "    public class C {\n",
        "        public int Go() { return UniqueFn(); }\n",
        "    }\n",
        "}\n",
    );
    let healthy_caller = concat!(
        "namespace HealthyApp {\n",
        "    public class H {\n",
        "        public int Go() { return HealthyFn(); }\n",
        "    }\n",
        "}\n",
    );

    let res = resolve_with_projects(
        &[
            ("Other/OtherUtil.cs", other_cs),
            ("BadXml/Caller.cs", caller),
            ("DynamicChoose/Caller.cs", caller),
            ("DynamicImport/Caller.cs", caller),
            ("Healthy/Tools.cs", healthy_shared),
            ("Healthy/Caller.cs", healthy_caller),
        ],
        &[
            ("BadXml/BadXml.csproj", "<Project><PropertyGroup></Project>"),
            (
                "DynamicChoose/DynamicChoose.csproj",
                r#"<Project Sdk="Microsoft.NET.Sdk"><Choose><When Condition="true"></When></Choose></Project>"#,
            ),
            (
                "DynamicImport/DynamicImport.csproj",
                r#"<Project Sdk="Microsoft.NET.Sdk"><Import Project="../Directory.Build.props" /></Project>"#,
            ),
            (
                "Healthy/Healthy.csproj",
                r#"<Project Sdk="Microsoft.NET.Sdk"><ItemGroup><Using Include="HealthyNs.Tools" Static="true" /></ItemGroup></Project>"#,
            ),
        ],
    );

    for bad_file in [
        "BadXml/Caller.cs",
        "DynamicChoose/Caller.cs",
        "DynamicImport/Caller.cs",
    ] {
        assert!(
            calls_from(&res, bad_file).is_empty(),
            "{bad_file} must fail closed instead of binding UniqueGlobal: {:?}",
            calls_from(&res, bad_file)
        );
        let unres = unresolved_from(&res, bad_file, "UniqueFn");
        assert_eq!(unres.len(), 1, "expected 1 unresolved row for {bad_file}");
        assert_eq!(
            unres[0].class,
            UnresolvedClass::Unresolved,
            "expected fail-closed Unresolved class for {bad_file}, got: {:?}",
            unres[0]
        );
        match &*unres[0].resolution {
            Resolution::Unresolved { reason } => {
                assert!(
                    reason.contains("unmodelled"),
                    "expected unmodelled reason for {bad_file}, got: {reason}"
                );
            }
            other => panic!("expected Resolution::Unresolved for {bad_file}, got: {other:?}"),
        }
    }

    assert_eq!(
        calls_from(&res, "Healthy/Caller.cs"),
        vec![(
            "Healthy/Caller.cs::H.Go".to_string(),
            "Healthy/Tools.cs::Tools.HealthyFn".to_string(),
            "ImportScoped".to_string(),
        )],
        "sibling healthy project must still resolve normally"
    );
}

#[test]
fn csharp_awaitable_task_and_valuetask_unwrap_while_collections_refuse() {
    let order_cs = concat!(
        "namespace Shop {\n",
        "    public class Order {\n",
        "        public void Process() {}\n",
        "        public void Archive() {}\n",
        "    }\n",
        "    public class OrderRepo {\n",
        "        public Task<Order> FindAsync() { return null; }\n",
        "        public ValueTask<Order> PeekAsync() { return default; }\n",
        "        public List<Order> ListAll() { return null; }\n",
        "        public IEnumerable<Order> StreamAll() { return null; }\n",
        "    }\n",
        "}\n",
    );
    let handler_cs = concat!(
        "namespace Shop {\n",
        "    public record OrderHandler(OrderRepo repo) {\n",
        "        public async Task HandleAsync() {\n",
        "            var order = await repo.FindAsync();\n",
        "            order.Process();\n",
        "            var peeked = await repo.PeekAsync();\n",
        "            peeked.Archive();\n",
        "        }\n",
        "        public void BadCollections() {\n",
        "            var list = repo.ListAll();\n",
        "            list.Process();\n",
        "            var seq = repo.StreamAll();\n",
        "            seq.Archive();\n",
        "        }\n",
        "    }\n",
        "}\n",
    );

    let res = resolve(&[
        ("Shop/Order.cs", order_cs),
        ("Shop/OrderHandler.cs", handler_cs),
    ]);

    let calls = calls_from(&res, "Shop/OrderHandler.cs");
    assert!(
        calls.iter().any(|(src, dst, _)| {
            src == "Shop/OrderHandler.cs::OrderHandler.HandleAsync"
                && dst == "Shop/Order.cs::Order.Process"
        }),
        "Task<Order> return type must unwrap to Order for order.Process(): {calls:?}"
    );
    assert!(
        calls.iter().any(|(src, dst, _)| {
            src == "Shop/OrderHandler.cs::OrderHandler.HandleAsync"
                && dst == "Shop/Order.cs::Order.Archive"
        }),
        "ValueTask<Order> return type must unwrap to Order for peeked.Archive(): {calls:?}"
    );
    assert!(
        !calls.iter().any(|(src, dst, _)| {
            src == "Shop/OrderHandler.cs::OrderHandler.BadCollections"
                && (dst == "Shop/Order.cs::Order.Process" || dst == "Shop/Order.cs::Order.Archive")
        }),
        "List<Order> and IEnumerable<Order> must NOT unwrap to Order: {calls:?}"
    );
}

const SIBLING_TYPES: &str = concat!(
    "namespace Shop {\n",
    "    public class A { public void Run() {} }\n",
    "    public class B { public void Stop() {} }\n",
    "}\n",
);

/// The file whose `body` is the one method of `Shop.User`.
fn sibling_user(body: &str) -> String {
    format!(
        "namespace Shop {{\n    public class User {{\n        public void Use(A[] xs, B[] ys, object o) {{\n{body}        }}\n    }}\n}}\n"
    )
}

/// C# reuses a local's name across sibling blocks with a different type in
/// each. The first declaration must not type a use of the second: that is an
/// edge to a method of the wrong class.
#[test]
fn a_name_redeclared_in_a_sibling_block_is_not_typed_by_the_first_declaration() {
    // `Run` is declared on `A` only, and both blocks call it, so an edge to
    // `A.Run` from the second block's receiver, a `B`, is a wrong one.
    let mut wrong = Vec::new();
    for (label, body) in [
        (
            "typed locals",
            "            { A x = Make(); System.Console.WriteLine(x); }\n            { B x = Other(); x.Run(); }\n",
        ),
        (
            // Bound by no `LocalBinding`, so typed by neither declaration.
            "foreach variables",
            "            foreach (A x in xs) { System.Console.WriteLine(x); }\n            foreach (B x in ys) { x.Run(); }\n",
        ),
        (
            "declaration patterns",
            "            if (o is A x) { System.Console.WriteLine(x); }\n            else { B x = Other(); x.Run(); }\n",
        ),
    ] {
        let user = sibling_user(body);
        let ext = extract_file("Shop/User.cs", &user);
        for binding in ext.local_bindings.iter().filter(|b| b.name == "x") {
            if binding.declared_type.is_some() {
                wrong.push(format!("{label}: typed by one declaration: {binding:?}"));
            }
        }
        let calls = calls_from(
            &resolve(&[("Shop/Types.cs", SIBLING_TYPES), ("Shop/User.cs", &user)]),
            "Shop/User.cs",
        );
        if calls.iter().any(|(_, dst, _)| dst.ends_with("A.Run")) {
            wrong.push(format!("{label}: a `B` receiver bound to `A.Run`: {calls:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Overloads share one qualified name, so a parameter two of them name alike
/// with different types is one binding key with two types. It is withdrawn in
/// both, by decision: the second overload's receiver is not typed by the
/// first's parameter (an edge to a method of the wrong class), and the price is
/// the first overload's own receiver-typed call. A parameter both overloads
/// type alike is untouched.
#[test]
fn a_parameter_two_overloads_type_differently_is_typed_by_neither() {
    let types = concat!(
        "namespace Shop {\n",
        "    public class A { public void Run() {} public void Stop() {} }\n",
        "    public class B { public void Stop() {} }\n",
        "    public class Log { public void Note() {} }\n",
        "}\n",
    );
    let user = concat!(
        "namespace Shop {\n",
        "    public class User {\n",
        "        public void Two(A a, Log log) { a.Run(); log.Note(); }\n",
        "        public void Two(B a, Log log) { a.Stop(); log.Note(); }\n",
        "    }\n",
        "}\n",
    );
    let ext = extract_file("Shop/User.cs", user);
    let typed = |name: &str| -> Vec<Option<&str>> {
        ext.local_bindings
            .iter()
            .filter(|b| b.name == name)
            .map(|b| b.declared_type.as_deref())
            .collect()
    };
    assert!(typed("a").iter().all(Option::is_none), "{:?}", typed("a"));
    assert!(
        !typed("log").is_empty() && typed("log").iter().all(|ty| *ty == Some("Log")),
        "{:?}",
        typed("log")
    );
    let calls = calls_from(
        &resolve(&[("Shop/Types.cs", types), ("Shop/User.cs", user)]),
        "Shop/User.cs",
    );
    let targets: Vec<&str> = calls.iter().map(|(_, dst, _)| dst.as_str()).collect();
    // The second overload's `a` is a `B`: `A.Stop` would be the wrong class.
    assert!(
        !targets.iter().any(|dst| dst.ends_with("A.Stop")),
        "{calls:?}"
    );
    // The cost this pins: the first overload's `a.Run()` is not answered
    // through the parameter's type either.
    assert!(
        !targets.iter().any(|dst| dst.ends_with("A.Run")),
        "{calls:?}"
    );
    assert!(
        targets.iter().any(|dst| dst.ends_with("Log.Note")),
        "{calls:?}"
    );
}

/// Two sibling blocks that agree on the type leave nothing to withdraw.
#[test]
fn a_name_redeclared_with_the_same_type_keeps_it() {
    let user = sibling_user(
        "            { A x = Make(); x.Run(); }\n            { A x = Make(); x.Run(); }\n",
    );
    let ext = extract_file("Shop/User.cs", &user);
    let typed: Vec<_> = ext
        .local_bindings
        .iter()
        .filter(|b| b.name == "x")
        .map(|b| b.declared_type.as_deref())
        .collect();
    assert!(
        !typed.is_empty() && typed.iter().all(|ty| *ty == Some("A")),
        "{typed:?}"
    );
    let calls = calls_from(
        &resolve(&[("Shop/Types.cs", SIBLING_TYPES), ("Shop/User.cs", &user)]),
        "Shop/User.cs",
    );
    assert!(
        calls.iter().any(|(_, dst, _)| dst.ends_with("A.Run")),
        "{calls:?}"
    );
}
