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
    match &rows[0].resolution {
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
    match &ambig_rows[0].resolution {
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
    // 1. Cross-file external `global using static External.GlobalTools;` blocks
    //    `UniqueGlobal` fallback with `UnresolvedClass::External`.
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
        "external `global using static` must block UniqueGlobal: {:?}",
        calls_from(&global_res, "App/Runner.cs")
    );
    let g_rows = unresolved_from(&global_res, "App/Runner.cs", "UniqueHelper");
    assert_eq!(g_rows.len(), 1);
    assert_eq!(
        g_rows[0].class,
        UnresolvedClass::External {
            module: "External.GlobalTools".to_string()
        }
    );
    match &g_rows[0].resolution {
        Resolution::Unresolved { reason } => {
            assert!(
                reason.contains("global using static") && reason.contains("External.GlobalTools"),
                "expected exact external global-using-static reason, got: {reason}"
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
    match &pre_rows[0].resolution {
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
fn corpus_scoped_global_usings_resolve_namespaces_aliases_and_statics_across_files() {
    let global_usings = concat!(
        "global using MyNs;\n",
        "global using Alias = AliasedNs.Target;\n",
        "global using NsAlias = AliasedNs;\n",
        "global using static StaticNs.MathTools;\n",
        "global using ExtAlias = External.Lib.Remote;\n",
    );
    let my_ns_worker = concat!(
        "namespace MyNs {\n",
        "    public class Worker {\n",
        "        public static int Run() { return 1; }\n",
        "    }\n",
        "}\n",
    );
    let aliased_target = concat!(
        "namespace AliasedNs {\n",
        "    public class Target {\n",
        "        public static int Ping() { return 2; }\n",
        "    }\n",
        "}\n",
    );
    let static_tools = concat!(
        "namespace StaticNs {\n",
        "    public static class MathTools {\n",
        "        public static int Double(int x) { return x * 2; }\n",
        "    }\n",
        "}\n",
    );
    let decoy = concat!(
        "namespace Decoy {\n",
        "    public class Remote {\n",
        "        public static int Fetch() { return 0; }\n",
        "    }\n",
        "}\n",
    );
    let consumer = concat!(
        "namespace App {\n",
        "    public class Consumer {\n",
        "        public Worker Field;\n",
        "        public Alias AliasedField;\n",
        "        public int Go() {\n",
        "            var a = new Alias();\n",
        "            var b = new NsAlias.Target();\n",
        "            return Worker.Run() + Alias.Ping() + Double(3) + ExtAlias.Fetch();\n",
        "        }\n",
        "    }\n",
        "}\n",
    );

    let res = resolve(&[
        ("GlobalUsings.cs", global_usings),
        ("MyNs/Worker.cs", my_ns_worker),
        ("AliasedNs/Target.cs", aliased_target),
        ("StaticNs/MathTools.cs", static_tools),
        ("Decoy/Remote.cs", decoy),
        ("App/Consumer.cs", consumer),
    ]);

    let calls = calls_from(&res, "App/Consumer.cs");
    for expected in [
        (
            "App/Consumer.cs::Consumer.Go".to_string(),
            "MyNs/Worker.cs::Worker.Run".to_string(),
            "ImportScoped".to_string(),
        ),
        (
            "App/Consumer.cs::Consumer.Go".to_string(),
            "AliasedNs/Target.cs::Target.Ping".to_string(),
            "ImportScoped".to_string(),
        ),
        (
            "App/Consumer.cs::Consumer.Go".to_string(),
            "AliasedNs/Target.cs::AliasedNs.Target".to_string(),
            "ImportScoped".to_string(),
        ),
        (
            "App/Consumer.cs::Consumer.Go".to_string(),
            "StaticNs/MathTools.cs::MathTools.Double".to_string(),
            "ImportScoped".to_string(),
        ),
    ] {
        assert!(
            calls.contains(&expected),
            "missing expected global-using call edge {expected:?} in {calls:?}"
        );
    }
    assert!(
        !calls.iter().any(|(_, dst, _)| dst.contains("Decoy")),
        "external global alias must never bind to Decoy: {calls:?}"
    );
    let ext_rows = unresolved_from(&res, "App/Consumer.cs", "Fetch");
    assert_eq!(ext_rows.len(), 1);
    assert_eq!(
        ext_rows[0].class,
        UnresolvedClass::External {
            module: "External.Lib.Remote".to_string()
        }
    );

    let refs = type_refs_from(&res, "App/Consumer.cs");
    assert!(
        refs.iter().any(|(f, s, r)| f == "MyNs/Worker.cs"
            && s == "MyNs/Worker.cs::MyNs.Worker"
            && r == "ImportScoped"),
        "global using Ns must resolve Worker type ref via ImportScoped: {refs:?}"
    );
    assert!(
        refs.iter().any(|(f, s, r)| f == "AliasedNs/Target.cs"
            && s == "AliasedNs/Target.cs::AliasedNs.Target"
            && r == "ImportScoped"),
        "global using Alias must resolve Alias type ref via ImportScoped: {refs:?}"
    );
}

#[test]
fn global_usings_yield_to_local_scope_and_abstain_when_conflicting() {
    let alpha_cs = concat!(
        "namespace Alpha {\n",
        "    public class Worker { public static int Run() { return 1; } }\n",
        "    public static class UtilA { public static int Shared() { return 1; } }\n",
        "}\n",
    );
    let beta_cs = concat!(
        "namespace Beta {\n",
        "    public class Worker { public static int Run() { return 2; } }\n",
        "    public static class UtilB { public static int Shared() { return 2; } }\n",
        "}\n",
    );
    let globals_cs = concat!(
        "global using Alpha;\n",
        "global using Beta;\n",
        "global using static Alpha.UtilA;\n",
        "global using static Beta.UtilB;\n",
    );
    // File-local `using Alpha;` disambiguates Worker even though global usings conflict.
    let local_wins_cs = concat!(
        "using Alpha;\n",
        "namespace App {\n",
        "    public class LocalWins {\n",
        "        public int Go() { return Worker.Run(); }\n",
        "    }\n",
        "}\n",
    );
    // No file-local using -> conflicting global usings abstain as Ambiguous.
    let ambig_cs = concat!(
        "namespace App {\n",
        "    public class Ambig {\n",
        "        public Worker Field;\n",
        "        public int Go() { return Worker.Run() + Shared(); }\n",
        "    }\n",
        "}\n",
    );

    let res = resolve(&[
        ("Alpha/Alpha.cs", alpha_cs),
        ("Beta/Beta.cs", beta_cs),
        ("GlobalUsings.cs", globals_cs),
        ("App/LocalWins.cs", local_wins_cs),
        ("App/Ambig.cs", ambig_cs),
    ]);

    assert_eq!(
        calls_from(&res, "App/LocalWins.cs"),
        vec![(
            "App/LocalWins.cs::LocalWins.Go".to_string(),
            "Alpha/Alpha.cs::Worker.Run".to_string(),
            "ImportScoped".to_string(),
        )],
        "file-local `using Alpha;` must win over conflicting global usings"
    );

    assert!(
        calls_from(&res, "App/Ambig.cs").is_empty(),
        "conflicting global usings must abstain on Worker.Run() and Shared(): {:?}",
        calls_from(&res, "App/Ambig.cs")
    );
    assert!(
        type_refs_from(&res, "App/Ambig.cs").is_empty(),
        "conflicting global usings must abstain on Worker type ref: {:?}",
        type_refs_from(&res, "App/Ambig.cs")
    );
    let shared_rows = unresolved_from(&res, "App/Ambig.cs", "Shared");
    assert_eq!(shared_rows.len(), 1);
    assert_eq!(shared_rows[0].class, UnresolvedClass::Unresolved);
    match &shared_rows[0].resolution {
        Resolution::Unresolved { reason } => {
            assert!(
                reason.contains("ambiguous") && reason.contains("global using static"),
                "expected ambiguous global using static reason, got: {reason}"
            );
        }
        other => panic!("expected Resolution::Unresolved, got {other:?}"),
    }
}

#[test]
fn csharp_typed_receivers_returns_and_non_class_scopes_resolve_end_to_end() {
    let globals_cs = "global using Domain;\n";
    let domain_cs = concat!(
        "namespace Domain {\n",
        "    public class User {\n",
        "        public void Activate() {}\n",
        "    }\n",
        "    public class Repo<T> {\n",
        "        public User Find() { return new User(); }\n",
        "    }\n",
        "    public class AuditService {\n",
        "        public void Record() {}\n",
        "    }\n",
        "}\n",
    );
    let app_cs = concat!(
        "namespace App {\n",
        "    public class Workflow {\n",
        "        private Repo<User> _repo;\n",
        "        public Domain.AuditService Audit { get; set; }\n",
        "        public void Execute(Repo<User> paramRepo) {\n",
        "            User found = paramRepo.Find();\n",
        "            found.Activate();\n",
        "            var fromField = _repo.Find();\n",
        "            fromField.Activate();\n",
        "            Audit.Record();\n",
        "        }\n",
        "    }\n",
        "    public record Runner(Domain.AuditService Svc) {\n",
        "        public void Run(User u) {\n",
        "            u.Activate();\n",
        "            Svc.Record();\n",
        "        }\n",
        "    }\n",
        "    public struct StructRunner {\n",
        "        public void Run(User u) {\n",
        "            u.Activate();\n",
        "        }\n",
        "    }\n",
        "}\n",
    );

    let res = resolve(&[
        ("GlobalUsings.cs", globals_cs),
        ("Domain/Domain.cs", domain_cs),
        ("App/Workflow.cs", app_cs),
    ]);

    let calls = calls_from(&res, "App/Workflow.cs");
    for (src, dst) in [
        (
            "App/Workflow.cs::Workflow.Execute",
            "Domain/Domain.cs::Repo.Find",
        ),
        (
            "App/Workflow.cs::Workflow.Execute",
            "Domain/Domain.cs::User.Activate",
        ),
        (
            "App/Workflow.cs::Workflow.Execute",
            "Domain/Domain.cs::AuditService.Record",
        ),
        (
            "App/Workflow.cs::Runner.Run",
            "Domain/Domain.cs::User.Activate",
        ),
        (
            "App/Workflow.cs::Runner.Run",
            "Domain/Domain.cs::AuditService.Record",
        ),
        (
            "App/Workflow.cs::StructRunner.Run",
            "Domain/Domain.cs::User.Activate",
        ),
    ] {
        assert!(
            calls.iter().any(|(s, d, _)| s == src && d == dst),
            "missing expected C# receiver/return call edge {src} -> {dst}; got: {calls:?}"
        );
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
