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
    // 1. Cross-file `global using` causes unresolved bare calls in sibling files
    //    to fail closed cleanly to Unmodelled rather than bind UniqueGlobal 0.9.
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
        "`global using` must fail closed instead of binding UniqueGlobal: {:?}",
        calls_from(&global_res, "App/Runner.cs")
    );
    let g_rows = unresolved_from(&global_res, "App/Runner.cs", "UniqueHelper");
    assert_eq!(g_rows.len(), 1);
    match g_rows[0].resolution.as_ref() {
        Resolution::Unresolved { reason } => {
            assert!(
                reason.contains("global using") && reason.contains("unmodelled"),
                "expected exact global-using unmodelled reason, got: {reason}"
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
