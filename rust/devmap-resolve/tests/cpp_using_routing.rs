//! Track B2 (`ft-b9d21ab4`): C++ `using` declarations/directives, namespace
//! aliases, enclosing-namespace lookup, qualified-call preservation, and
//! pre-M2 fail-closed behavior.

use devmap_extract::extract_file;
use devmap_extract::model::{EdgeKind, Extraction};
use devmap_resolve::model::{Resolution, ResolutionResult, UnresolvedClass, UnresolvedReference};
use devmap_resolve::Resolver;

fn resolve_extractions(extractions: &[Extraction]) -> ResolutionResult {
    let mut resolver = Resolver::new();
    resolver.index_extractions(extractions);
    resolver.resolve_all(extractions).unwrap()
}

fn resolve(all: &[(&str, &str)]) -> ResolutionResult {
    let extractions: Vec<Extraction> = all
        .iter()
        .map(|(path, source)| extract_file(path, source))
        .collect();
    resolve_extractions(&extractions)
}

fn calls_from(result: &ResolutionResult, file: &str) -> Vec<(String, String, String)> {
    result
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
        .collect()
}

fn unresolved_from<'a>(
    result: &'a ResolutionResult,
    file: &str,
    callee: &str,
) -> Vec<&'a UnresolvedReference> {
    result
        .unresolved
        .iter()
        .filter(|u| u.source_file == file && u.callee_name == callee)
        .collect()
}

/// Original `ks2/cpp4` repro (C1 / C1b): `using ext::trimx;` MUST block
/// `UniqueGlobal 0.9` binding to an in-repo namesake `strs.hpp::mylib.trimx`,
/// and MUST record an `External` ledger row with an explicit reason naming
/// `ext`.
#[test]
fn external_using_declaration_blocks_unique_global_ks2_cpp4_repro() {
    let strs = "namespace mylib { int trimx(int v) { return v + 1; } }\n";
    let app = concat!(
        "#include \"extlib.hpp\"\n",
        "#include \"strs.hpp\"\n",
        "using ext::trimx;\n",
        "int app(int v) { return trimx(v); }\n",
    );
    let result = resolve(&[("repo/strs.hpp", strs), ("repo/app.cpp", app)]);
    let calls = calls_from(&result, "repo/app.cpp");
    assert!(
        calls.is_empty(),
        "external `using ext::trimx;` must never bind in-repo strs.hpp::mylib.trimx: {calls:?}"
    );
    let rows = unresolved_from(&result, "repo/app.cpp", "trimx");
    assert_eq!(rows.len(), 1, "expected 1 ledger row for trimx: {rows:?}");
    assert_eq!(
        rows[0].class,
        UnresolvedClass::External {
            module: "ext::trimx".to_string()
        }
    );
    match rows[0].resolution.as_ref() {
        Resolution::Unresolved { reason } => {
            assert!(
                reason.contains("using-declaration") && reason.contains("ext"),
                "ledger reason must name external using-declaration and ext: {reason:?}"
            );
        }
        other => panic!("expected Unresolved with reason, got {other:?}"),
    }
}

/// C2 / b4: in-repo `using mylib::trimx;` binds `mylib.trimx` deterministically
/// (`ImportScoped`) even when an unrelated global or other-namespace namesake
/// exists.
#[test]
fn in_repo_using_declaration_binds_matching_namespace_over_other_namesakes() {
    let strs = "namespace mylib { int trimx(int v) { return v + 1; } }\n";
    let other = "namespace other { int trimx(int v) { return v + 2; } }\n";
    let app = concat!(
        "#include \"strs.hpp\"\n",
        "#include \"other.hpp\"\n",
        "using mylib::trimx;\n",
        "int app(int v) { return trimx(v); }\n",
    );
    let result = resolve(&[
        ("repo/strs.hpp", strs),
        ("repo/other.hpp", other),
        ("repo/app.cpp", app),
    ]);
    let calls = calls_from(&result, "repo/app.cpp");
    assert_eq!(
        calls,
        vec![(
            "repo/app.cpp::app".to_string(),
            "repo/strs.hpp::mylib.trimx".to_string(),
            "ImportScoped".to_string(),
        )],
        "in-repo `using mylib::trimx;` must bind mylib.trimx via ImportScoped: {calls:?}"
    );
}

/// C7: block-scoped `using ext::trimx;` shadows inside `app1` only and MUST NOT
/// leak to sibling function `app2`, which still resolves global `gfun.hpp::trimx`.
#[test]
fn block_scoped_using_shadows_only_inside_its_block() {
    let gfun = "int trimx(int v) { return v + 3; }\n";
    let app = concat!(
        "#include \"extlib.hpp\"\n",
        "#include \"gfun.hpp\"\n",
        "int app1(int v) { using ext::trimx; return trimx(v); }\n",
        "int app2(int v) { return trimx(v); }\n",
    );
    let result = resolve(&[("repo/gfun.hpp", gfun), ("repo/app.cpp", app)]);
    let calls = calls_from(&result, "repo/app.cpp");
    assert!(
        !calls.iter().any(|(src, _, _)| src == "repo/app.cpp::app1"),
        "app1 has block-scoped `using ext::trimx;` and must not bind gfun::trimx: {calls:?}"
    );
    assert!(
        calls
            .iter()
            .any(|(src, tgt, _)| src == "repo/app.cpp::app2" && tgt == "repo/gfun.hpp::trimx"),
        "app2 must still bind global gfun.hpp::trimx: {calls:?}"
    );
    let rows = unresolved_from(&result, "repo/app.cpp", "trimx");
    assert_eq!(
        rows.len(),
        1,
        "app1's blocked call keeps its ledger row: {rows:?}"
    );
    assert_eq!(rows[0].source_symbol, "repo/app.cpp::app1");
    assert_eq!(
        rows[0].class,
        UnresolvedClass::External {
            module: "ext::trimx".to_string()
        }
    );
}

/// C8: class member `C::trimx` hides outer file-scope `using ext::trimx;`.
#[test]
fn class_member_hides_outer_using_declaration() {
    let app = concat!(
        "#include \"extlib.hpp\"\n",
        "using ext::trimx;\n",
        "struct C {\n",
        "  int trimx(int a, int b) { return a + b; }\n",
        "  int app(int v) { return trimx(v, 1); }\n",
        "};\n",
    );
    let result = resolve(&[("repo/c8.cpp", app)]);
    let calls = calls_from(&result, "repo/c8.cpp");
    assert!(
        calls
            .iter()
            .any(|(s, t, _)| s == "repo/c8.cpp::C.app" && t == "repo/c8.cpp::C.trimx"),
        "class member C.trimx must hide outer `using ext::trimx;`: {calls:?}"
    );
}

/// C3 / C3b: `using namespace ext;` MUST block `UniqueGlobal 0.9` binding to
/// `strs.hpp::mylib.trimx` and record an explicit unmodelled/external reason.
#[test]
fn external_using_directive_blocks_unique_global_with_explicit_reason() {
    let strs = "namespace mylib { int trimx(int v) { return v + 1; } }\n";
    let app = concat!(
        "#include \"extlib.hpp\"\n",
        "#include \"strs.hpp\"\n",
        "using namespace ext;\n",
        "int app(int v) { return trimx(v); }\n",
    );
    let result = resolve(&[("repo/strs.hpp", strs), ("repo/app.cpp", app)]);
    let calls = calls_from(&result, "repo/app.cpp");
    assert!(
        calls.is_empty(),
        "`using namespace ext;` must block UniqueGlobal to mylib.trimx: {calls:?}"
    );
    let rows = unresolved_from(&result, "repo/app.cpp", "trimx");
    assert_eq!(rows.len(), 1, "expected 1 ledger row for trimx: {rows:?}");
    assert_eq!(
        rows[0].class,
        UnresolvedClass::External {
            module: "ext".to_string()
        }
    );
    match rows[0].resolution.as_ref() {
        Resolution::Unresolved { reason } => {
            assert!(
                reason.contains("using-directive")
                    && reason.contains("ext")
                    && reason.contains("unmodelled"),
                "reason must explain unmodelled external using-directive: {reason:?}"
            );
        }
        other => panic!("expected Unresolved with reason, got {other:?}"),
    }
}

/// C4 & C6: `using namespace ext;` competing with an in-repo global (`gfun.hpp`)
/// or an in-repo `using namespace mylib;` abstains as ambiguous with explicit
/// ledger reason.
#[test]
fn external_using_directive_competing_with_in_repo_abstains_ambiguous() {
    let gfun = "int trimx(int v) { return v + 1; }\n";
    let app_c6 = concat!(
        "#include \"extlib.hpp\"\n",
        "#include \"gfun.hpp\"\n",
        "using namespace ext;\n",
        "int app(int v) { return trimx(v); }\n",
    );
    let res_c6 = resolve(&[("repo/gfun.hpp", gfun), ("repo/c6.cpp", app_c6)]);
    assert!(
        calls_from(&res_c6, "repo/c6.cpp").is_empty(),
        "C6: external using-directive vs cross-file global must abstain"
    );
    let rows_c6 = unresolved_from(&res_c6, "repo/c6.cpp", "trimx");
    assert_eq!(rows_c6.len(), 1);
    assert_eq!(rows_c6[0].class, UnresolvedClass::Unresolved);
    match rows_c6[0].resolution.as_ref() {
        Resolution::Unresolved { reason } => {
            assert!(
                reason.contains("ambiguous") && reason.contains("ext"),
                "C6 reason must report ambiguity with ext: {reason:?}"
            );
        }
        other => panic!("expected Unresolved, got {other:?}"),
    }
}

/// In-repo `using namespace in_repo_ns;` resolves a unique member cleanly and
/// abstains when two in-repo namespaces both supply the name.
#[test]
fn in_repo_using_directive_resolves_unique_and_abstains_on_ambiguity() {
    let ns_a = "namespace ns_a { int compute(int v) { return v + 1; } }\n";
    let ns_b = "namespace ns_b { int compute(int v) { return v + 2; } }\n";
    let unique_app = concat!(
        "#include \"a.hpp\"\n",
        "#include \"b.hpp\"\n",
        "using namespace ns_a;\n",
        "int app(int v) { return compute(v); }\n",
    );
    let res_unique = resolve(&[
        ("repo/a.hpp", ns_a),
        ("repo/b.hpp", ns_b),
        ("repo/unique.cpp", unique_app),
    ]);
    assert_eq!(
        calls_from(&res_unique, "repo/unique.cpp"),
        vec![(
            "repo/unique.cpp::app".to_string(),
            "repo/a.hpp::ns_a.compute".to_string(),
            "ImportScoped".to_string(),
        )]
    );

    let ambig_app = concat!(
        "#include \"a.hpp\"\n",
        "#include \"b.hpp\"\n",
        "using namespace ns_a;\n",
        "using namespace ns_b;\n",
        "int app(int v) { return compute(v); }\n",
    );
    let res_ambig = resolve(&[
        ("repo/a.hpp", ns_a),
        ("repo/b.hpp", ns_b),
        ("repo/ambig.cpp", ambig_app),
    ]);
    assert!(
        calls_from(&res_ambig, "repo/ambig.cpp").is_empty(),
        "two competing in-repo `using namespace` directives must abstain"
    );
    let rows = unresolved_from(&res_ambig, "repo/ambig.cpp", "compute");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].class, UnresolvedClass::Unresolved);
    match rows[0].resolution.as_ref() {
        Resolution::Unresolved { reason } => {
            assert!(
                reason.contains("ambiguous"),
                "ambiguous directive reason expected: {reason:?}"
            );
        }
        other => panic!("expected Unresolved, got {other:?}"),
    }
}

/// `namespace alias = a::b;` expands `alias::f()` to `a::b::f()`, and an alias
/// pointing to an external namespace (`namespace ext_a = ext::sub;`) abstains
/// with an explicit `External` ledger row rather than binding an in-repo namesake.
#[test]
fn namespace_alias_expands_in_repo_and_abstains_external() {
    let lib = "namespace a { namespace b { int f(int x) { return x * 2; } } }\n";
    let app = concat!(
        "#include \"lib.hpp\"\n",
        "namespace alias = a::b;\n",
        "namespace ext_a = ext::sub;\n",
        "int run_in_repo(int x) { return alias::f(x); }\n",
        "int run_ext(int x) { return ext_a::f(x); }\n",
    );
    let result = resolve(&[("repo/lib.hpp", lib), ("repo/app.cpp", app)]);
    let calls = calls_from(&result, "repo/app.cpp");
    assert_eq!(
        calls,
        vec![(
            "repo/app.cpp::run_in_repo".to_string(),
            "repo/lib.hpp::a.b.f".to_string(),
            "ImportScoped".to_string(),
        )],
        "alias::f() must bind a.b.f, and ext_a::f() must abstain: {calls:?}"
    );
    let ext_rows = unresolved_from(&result, "repo/app.cpp", "f");
    assert_eq!(ext_rows.len(), 1);
    assert_eq!(ext_rows[0].source_symbol, "repo/app.cpp::run_ext");
    assert_eq!(
        ext_rows[0].class,
        UnresolvedClass::External {
            module: "ext::sub::f".to_string()
        }
    );
    match ext_rows[0].resolution.as_ref() {
        Resolution::Unresolved { reason } => {
            assert!(
                reason.contains("namespace alias") && reason.contains("ext::sub"),
                "external alias reason must name alias and target: {reason:?}"
            );
        }
        other => panic!("expected Unresolved, got {other:?}"),
    }
}

/// Enclosing namespace preference (C5): `namespace a { int f(); int g() { return f(); } }`
/// beside `namespace b { int f(); }` and global `int f();` binds `a.f`.
#[test]
fn enclosing_namespace_prefers_own_namespace_over_other_namespaces_and_global() {
    let src = concat!(
        "int f(int v) { return v; }\n",
        "namespace b { int f(int v) { return v + 2; } }\n",
        "namespace a {\n",
        "  int f(double v) { return 1; }\n",
        "  int g() { return f(1); }\n",
        "}\n",
    );
    let result = resolve(&[("repo/c5.cpp", src)]);
    let calls = calls_from(&result, "repo/c5.cpp");
    assert_eq!(
        calls,
        vec![(
            "repo/c5.cpp::a.g".to_string(),
            "repo/c5.cpp::a.f".to_string(),
            "SameFile".to_string(),
        )],
        "enclosing namespace a must bind a.f over global f and b.f: {calls:?}"
    );
}

/// Qualified calls `ext::f()` / `a::f()` / `a::b::f()` / `::f()` keep their
/// full qualifiers (never stripped to bare `f()`).
#[test]
fn qualified_calls_keep_qualifier_and_route_accurately() {
    let lib = concat!(
        "int f() { return 0; }\n",
        "namespace a { int f() { return 1; } }\n",
        "namespace a::b { int f() { return 2; } }\n",
    );
    let app = concat!(
        "#include \"lib.hpp\"\n",
        "int call_a() { return a::f(); }\n",
        "int call_ab() { return a::b::f(); }\n",
        "int call_global() { return ::f(); }\n",
        "int call_ext() { return ext::sub::f(); }\n",
    );
    let result = resolve(&[("repo/lib.hpp", lib), ("repo/app.cpp", app)]);
    let calls = calls_from(&result, "repo/app.cpp");
    assert!(
        calls
            .iter()
            .any(|(s, t, _)| s == "repo/app.cpp::call_a" && t == "repo/lib.hpp::a.f"),
        "a::f() must bind a.f: {calls:?}"
    );
    assert!(
        calls
            .iter()
            .any(|(s, t, _)| s == "repo/app.cpp::call_ab" && t == "repo/lib.hpp::a.b.f"),
        "a::b::f() must bind a.b.f: {calls:?}"
    );
    assert!(
        calls
            .iter()
            .any(|(s, t, _)| s == "repo/app.cpp::call_global" && t == "repo/lib.hpp::f"),
        "::f() must bind global f: {calls:?}"
    );
    assert!(
        !calls.iter().any(|(s, _, _)| s == "repo/app.cpp::call_ext"),
        "ext::sub::f() must never bind an in-repo f: {calls:?}"
    );
    let ext_rows = unresolved_from(&result, "repo/app.cpp", "f");
    assert_eq!(ext_rows.len(), 1);
    assert_eq!(ext_rows[0].source_symbol, "repo/app.cpp::call_ext");
    assert_eq!(ext_rows[0].receiver.as_deref(), Some("ext::sub"));
}

/// Pre-M2 payload (`cpp_using_extracted == false`) MUST fail closed cleanly
/// with an explicit ledger reason rather than fabricating `UniqueGlobal 0.9`
/// over a missing M2 table.
#[test]
fn pre_m2_payload_without_cpp_using_extracted_fails_closed() {
    let strs = extract_file(
        "repo/strs.hpp",
        "namespace mylib { int trimx(int v) { return v + 1; } }\n",
    );
    // Simulate a pre-M2 serialized payload where `cpp_usings` and
    // `cpp_using_extracted` were absent (deserialized to defaults).
    let mut app = extract_file("repo/app.cpp", "int app(int v) { return trimx(v); }\n");
    app.cpp_usings.clear();
    app.cpp_namespace_scopes.clear();
    app.cpp_using_extracted = false;

    let result = resolve_extractions(&[strs, app]);
    let calls = calls_from(&result, "repo/app.cpp");
    assert!(
        calls.is_empty(),
        "pre-M2 C++ payload must fail closed instead of fabricating UniqueGlobal: {calls:?}"
    );
    let rows = unresolved_from(&result, "repo/app.cpp", "trimx");
    assert_eq!(rows.len(), 1, "expected 1 pre-M2 ledger row: {rows:?}");
    match rows[0].resolution.as_ref() {
        Resolution::Unresolved { reason } => {
            assert!(
                reason.contains("pre-M2") && reason.contains("unmodelled"),
                "pre-M2 ledger reason must name pre-M2 unmodelled: {reason:?}"
            );
        }
        other => panic!("expected Unresolved with pre-M2 reason, got {other:?}"),
    }
}

/// C9 (ADL) & C11 (transitive global include): C++ files with NO `using`
/// directives/declarations and `cpp_using_extracted == true` MUST NOT regress
/// legitimate `UniqueGlobal` edges.
#[test]
fn no_using_cpp_file_preserves_adl_and_global_include_edges() {
    let strs = concat!(
        "namespace mylib {\n",
        "  struct T {};\n",
        "  int adl(T t) { return 1; }\n",
        "}\n",
    );
    let gfun = "int gtrim(int v) { return v + 1; }\n";
    let app = concat!(
        "#include \"strs.hpp\"\n",
        "#include \"gfun.hpp\"\n",
        "int app(mylib::T t, int v) { return adl(t) + gtrim(v); }\n",
    );
    let result = resolve(&[
        ("repo/strs.hpp", strs),
        ("repo/gfun.hpp", gfun),
        ("repo/app.cpp", app),
    ]);
    let calls = calls_from(&result, "repo/app.cpp");
    assert!(
        calls.iter().any(|(s, t, r)| s == "repo/app.cpp::app"
            && t == "repo/strs.hpp::mylib.adl"
            && r == "UniqueGlobal"),
        "C9 ADL call must still resolve via UniqueGlobal: {calls:?}"
    );
    assert!(
        calls.iter().any(|(s, t, r)| s == "repo/app.cpp::app"
            && t == "repo/gfun.hpp::gtrim"
            && r == "UniqueGlobal"),
        "C11 global include call must still resolve via UniqueGlobal: {calls:?}"
    );
}

/// Durable store JSON round-trip preserves `cpp_usings`,
/// `cpp_namespace_scopes`, and `cpp_using_extracted`, producing identical
/// routing verdicts before and after persistence.
#[test]
fn durable_store_json_round_trip_preserves_cpp_usings_and_routing() {
    let raw_exts = [
        extract_file(
            "repo/strs.hpp",
            "namespace mylib { int trimx(int v) { return v + 1; } }\n",
        ),
        extract_file(
            "repo/app.cpp",
            concat!(
                "#include \"extlib.hpp\"\n",
                "#include \"strs.hpp\"\n",
                "using ext::trimx;\n",
                "namespace alias = mylib;\n",
                "int blocked(int v) { return trimx(v); }\n",
                "int via_alias(int v) { return alias::trimx(v); }\n",
            ),
        ),
    ];

    let reloaded: Vec<Extraction> = raw_exts
        .iter()
        .map(|ext| {
            let durable = ext.for_durable_store();
            let json = serde_json::to_string(&durable).expect("serialize durable extraction");
            serde_json::from_str::<Extraction>(&json).expect("deserialize durable extraction")
        })
        .collect();

    assert!(reloaded[0].cpp_using_extracted);
    assert_eq!(reloaded[0].cpp_namespace_scopes.len(), 1);
    assert!(reloaded[1].cpp_using_extracted);
    assert_eq!(reloaded[1].cpp_usings.len(), 2);

    let result = resolve_extractions(&reloaded);
    let calls = calls_from(&result, "repo/app.cpp");
    assert_eq!(
        calls,
        vec![(
            "repo/app.cpp::via_alias".to_string(),
            "repo/strs.hpp::mylib.trimx".to_string(),
            "ImportScoped".to_string(),
        )],
        "durable round-trip must preserve both ext block and alias bind: {calls:?}"
    );
    let rows = unresolved_from(&result, "repo/app.cpp", "trimx");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].source_symbol, "repo/app.cpp::blocked");
    assert_eq!(
        rows[0].class,
        UnresolvedClass::External {
            module: "ext::trimx".to_string()
        }
    );
}

/// C-P06b: outer `namespace al = a::b; using al::f;` (and `using namespace al;`)
/// binds at the using-statement's own declaration site, so an inner block
/// `namespace al = ext;` must NOT rewrite the outer `using` to `ext::f`.
#[test]
fn inner_alias_rebind_does_not_rewrite_outer_in_repo_using_declaration_or_directive() {
    let lib = "namespace a { namespace b { int f(int x) { return x + 1; } int g(int x) { return x + 2; } } }\n";
    let app = concat!(
        "namespace al = a::b;\n",
        "using al::f;\n",
        "int main_decl(int x) {\n",
        "  namespace al = ext;\n",
        "  return f(x) + al::f(x);\n",
        "}\n",
    );
    let exts = [
        extract_file("repo/lib.hpp", lib),
        extract_file("repo/app.cpp", app),
    ];
    let result = resolve_extractions(&exts);
    let calls = calls_from(&result, "repo/app.cpp");
    assert_eq!(
        calls,
        vec![(
            "repo/app.cpp::main_decl".to_string(),
            "repo/lib.hpp::a.b.f".to_string(),
            "ImportScoped".to_string(),
        )],
        "C-P06b: bare f() must still bind a.b.f via outer `using al::f;`, while al::f() abstains: calls={calls:?}, usings={:?}, scope_locals={:?}, raw_calls={:?}, unresolved={:?}",
        exts[1].cpp_usings,
        exts[1].scope_locals,
        exts[1].calls,
        unresolved_from(&result, "repo/app.cpp", "f"),
    );
    let rows = unresolved_from(&result, "repo/app.cpp", "f");
    assert_eq!(rows.len(), 1, "only al::f() should be unresolved: {rows:?}");
    assert_eq!(
        rows[0].class,
        UnresolvedClass::External {
            module: "ext::f".to_string()
        }
    );

    // Same invariant for `using namespace al;`:
    let app_dir = concat!(
        "namespace al = a::b;\n",
        "using namespace al;\n",
        "int main_dir(int x) {\n",
        "  namespace al = ext;\n",
        "  return g(x);\n",
        "}\n",
    );
    let res_dir = resolve(&[("repo/lib.hpp", lib), ("repo/app_dir.cpp", app_dir)]);
    assert_eq!(
        calls_from(&res_dir, "repo/app_dir.cpp"),
        vec![(
            "repo/app_dir.cpp::main_dir".to_string(),
            "repo/lib.hpp::a.b.g".to_string(),
            "ImportScoped".to_string(),
        )],
        "C-P06b directive: inner `namespace al = ext;` must not rewrite outer `using namespace al;`"
    );
}

/// C-P06c: outer `namespace al = ext; using al::f;` (and `using namespace al;`)
/// stays bound to external `ext` even when an inner block rebinds
/// `namespace al = a::b;`. Bare `f()` must remain blocked as `External`.
#[test]
fn inner_alias_rebind_does_not_leak_outer_external_using_to_in_repo_target() {
    let lib = "namespace a { namespace b { int f(int x) { return x + 1; } int g(int x) { return x + 2; } } }\n";
    let app = concat!(
        "namespace al = ext;\n",
        "using al::f;\n",
        "int main_decl(int x) {\n",
        "  namespace al = a::b;\n",
        "  return f(x) + al::f(x);\n",
        "}\n",
    );
    let exts = [
        extract_file("repo/lib.hpp", lib),
        extract_file("repo/app.cpp", app),
    ];
    let result = resolve_extractions(&exts);
    let calls = calls_from(&result, "repo/app.cpp");
    assert_eq!(
        calls,
        vec![(
            "repo/app.cpp::main_decl".to_string(),
            "repo/lib.hpp::a.b.f".to_string(),
            "ImportScoped".to_string(),
        )],
        "C-P06c: only qualified al::f() may bind a.b.f; bare f() must stay blocked: {calls:?}"
    );
    let rows = unresolved_from(&result, "repo/app.cpp", "f");
    assert_eq!(
        rows.len(),
        1,
        "C-P06c: bare f() must be blocked as External ext::f: {rows:?}"
    );
    assert_eq!(
        rows[0].class,
        UnresolvedClass::External {
            module: "ext::f".to_string()
        },
        "C-P06c row={:?}, usings={:?}, scope_locals={:?}, raw_calls={:?}",
        rows[0],
        exts[1].cpp_usings,
        exts[1].scope_locals,
        exts[1].calls,
    );

    // Same invariant for `using namespace al;` targeting external `ext`:
    let app_dir = concat!(
        "namespace al = ext;\n",
        "using namespace al;\n",
        "int main_dir(int x) {\n",
        "  namespace al = a::b;\n",
        "  return g(x);\n",
        "}\n",
    );
    let res_dir = resolve(&[("repo/lib.hpp", lib), ("repo/app_dir.cpp", app_dir)]);
    assert!(
        calls_from(&res_dir, "repo/app_dir.cpp").is_empty(),
        "C-P06c directive: bare g() must remain blocked by outer external `using namespace al;`"
    );
    let dir_rows = unresolved_from(&res_dir, "repo/app_dir.cpp", "g");
    assert_eq!(dir_rows.len(), 1);
    assert_eq!(
        dir_rows[0].class,
        UnresolvedClass::External {
            module: "ext".to_string()
        }
    );
}

/// C-P11: anonymous-namespace declarations (`namespace { ... }`) in non-header
/// `.cpp` files are TU-private: a bare call in the same file binds `SameFile`,
/// while a cross-file bare call in `main.cpp` NEVER binds `a.cpp::anon.anon_secret`
/// at `UniqueGlobal 0.90`.
#[test]
fn anonymous_namespace_function_is_tu_private_and_never_binds_cross_file() {
    let tu_a = concat!(
        "namespace {\n",
        "  int anon_secret() { return 42; }\n",
        "}\n",
        "int local_caller() { return anon_secret(); }\n",
    );
    let main_cpp = "int main() { return anon_secret(); }\n";
    let result = resolve(&[("repo/a.cpp", tu_a), ("repo/main.cpp", main_cpp)]);

    assert_eq!(
        calls_from(&result, "repo/a.cpp"),
        vec![(
            "repo/a.cpp::local_caller".to_string(),
            "repo/a.cpp::anon.anon_secret".to_string(),
            "SameFile".to_string(),
        )],
        "same-file call to anonymous-namespace helper must bind SameFile"
    );
    assert!(
        calls_from(&result, "repo/main.cpp").is_empty(),
        "C-P11: cross-file bare call must NEVER bind a.cpp::anon.anon_secret at UniqueGlobal 0.90"
    );
}

/// BLOCK-5 (same-file TU-private helpers in a shared namespace): inside
/// `namespace mlx::core`, a file's own `static` or anonymous-namespace helper
/// resolves as `SameFile` even when another file defines a same-named function
/// in `namespace mlx::core`, and a third file resolves cleanly to the unique
/// non-private definition without colliding on the TU-private helpers.
#[test]
fn same_file_static_and_anon_helpers_beat_cross_file_namespace_namesake() {
    let public_tu = "namespace mlx { namespace core { int helper(int v) { return v + 1; } } }\n";
    let static_tu = concat!(
        "namespace mlx { namespace core {\n",
        "  static int helper(int v) { return v + 2; }\n",
        "  int run_static(int v) { return helper(v); }\n",
        "} }\n",
    );
    let anon_tu = concat!(
        "namespace mlx { namespace core {\n",
        "  namespace { int helper(int v) { return v + 3; } }\n",
        "  int run_anon(int v) { return helper(v); }\n",
        "} }\n",
    );
    let caller_tu = concat!(
        "namespace mlx { namespace core {\n",
        "  int run_public(int v) { return helper(v); }\n",
        "} }\n",
    );
    let result = resolve(&[
        ("mlx/public.cpp", public_tu),
        ("mlx/static_user.cpp", static_tu),
        ("mlx/anon_user.cpp", anon_tu),
        ("mlx/caller.cpp", caller_tu),
    ]);

    assert_eq!(
        calls_from(&result, "mlx/static_user.cpp"),
        vec![(
            "mlx/static_user.cpp::mlx.core.run_static".to_string(),
            "mlx/static_user.cpp::mlx.core.helper".to_string(),
            "SameFile".to_string(),
        )],
        "same-file static helper must bind SameFile over cross-file namesake"
    );
    assert_eq!(
        calls_from(&result, "mlx/anon_user.cpp"),
        vec![(
            "mlx/anon_user.cpp::mlx.core.run_anon".to_string(),
            "mlx/anon_user.cpp::mlx.core.anon.helper".to_string(),
            "SameFile".to_string(),
        )],
        "same-file anonymous-namespace helper must bind SameFile over cross-file namesake"
    );
    assert_eq!(
        calls_from(&result, "mlx/caller.cpp"),
        vec![(
            "mlx/caller.cpp::mlx.core.run_public".to_string(),
            "mlx/public.cpp::mlx.core.helper".to_string(),
            "SamePackage".to_string(),
        )],
        "cross-file caller must resolve uniquely to non-private mlx/public.cpp::mlx.core.helper"
    );
}

/// BLOCK-5 (`.h` declaration + `.cpp` definition pair in the same namespace):
/// `mlx/ops.h::mlx.core.zeros` + `mlx/ops.cpp::mlx.core.zeros` resolves
/// uniquely to the `.cpp` definition (`mlx/ops.cpp::mlx.core.zeros`), while two
/// competing `.cpp` definitions stay honestly ambiguous for a third file.
#[test]
fn header_decl_plus_unique_cpp_def_pair_resolves_to_cpp_def_but_multi_cpp_stays_ambiguous() {
    let ops_h = "namespace mlx { namespace core { int zeros(int n); } }\n";
    let ops_cpp = "namespace mlx { namespace core { int zeros(int n) { return n; } } }\n";
    let caller_cpp = concat!(
        "namespace mlx { namespace core {\n",
        "  int use_zeros(int n) { return zeros(n); }\n",
        "} }\n",
    );
    let pair_res = resolve(&[
        ("mlx/ops.h", ops_h),
        ("mlx/ops.cpp", ops_cpp),
        ("mlx/caller.cpp", caller_cpp),
    ]);
    assert_eq!(
        calls_from(&pair_res, "mlx/caller.cpp"),
        vec![(
            "mlx/caller.cpp::mlx.core.use_zeros".to_string(),
            "mlx/ops.cpp::mlx.core.zeros".to_string(),
            "SamePackage".to_string(),
        )],
        ".h decl + unique .cpp def pair must resolve cleanly to .cpp def"
    );

    // Genuine multi-definition collision (two `.cpp` files defining the same
    // `(namespace, name)`): a third file stays honestly ambiguous, while each
    // defining `.cpp` still resolves its own local call as `SameFile`.
    let ops_cpu = concat!(
        "namespace mlx { namespace core {\n",
        "  int zeros(int n) { return n; }\n",
        "  int cpu_self(int n) { return zeros(n); }\n",
        "} }\n",
    );
    let ops_metal = "namespace mlx { namespace core { int zeros(int n) { return n * 2; } } }\n";
    let multi_res = resolve(&[
        ("mlx/ops.h", ops_h),
        ("mlx/ops_cpu.cpp", ops_cpu),
        ("mlx/ops_metal.cpp", ops_metal),
        ("mlx/caller.cpp", caller_cpp),
    ]);
    assert!(
        calls_from(&multi_res, "mlx/caller.cpp").is_empty(),
        "two .cpp definitions must remain ambiguous for a third file"
    );
    let rows = unresolved_from(&multi_res, "mlx/caller.cpp", "zeros");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].class, UnresolvedClass::Unresolved);
    assert_eq!(
        calls_from(&multi_res, "mlx/ops_cpu.cpp"),
        vec![(
            "mlx/ops_cpu.cpp::mlx.core.cpu_self".to_string(),
            "mlx/ops_cpu.cpp::mlx.core.zeros".to_string(),
            "SameFile".to_string(),
        )],
        "same-file caller in ops_cpu.cpp still binds SameFile"
    );
}

/// NIT-2 (`global_candidates` `.h` + unique non-header impl collapse):
/// - A bare call with no `using` that falls through to `global_candidates`
///   collapses `.h` declaration(s) + exactly one `.cpp` definition of the same
///   qualified name and `SymbolKind` to that unique `.cpp` definition
///   (`UniqueGlobal`), e.g. `benchmarks/cpp/single_ops.cpp -> scatter_add`.
/// - 2+ `.cpp` definitions, 2+ headers with no unique `.cpp` definition, or
///   mixed kinds (`Function` + `Method`) stay strictly `AmbiguousGlobal`.
/// - A plain-C `.c` caller calling a `.h` + `.cpp` `Method` pair is still
///   declined by `plain_c_caller_declines_method` even after collapse.
#[test]
fn global_candidates_collapses_cstyle_header_plus_unique_impl_and_keeps_ambiguity_and_plain_c_gate()
{
    // 1. `.h` (re-parsed as C++ via C++17 `namespace mlx::core`) + unique `.cpp`
    //    definition collapses to `.cpp` via UniqueGlobal.
    let ops_h = concat!(
        "namespace mlx::core {\n",
        "  int scatter_add(int a, int b);\n",
        "  inline int scatter_add(int a) { return scatter_add(a, 0); }\n",
        "}\n",
    );
    let ops_cpp = "namespace mlx::core { int scatter_add(int a, int b) { return a + b; } }\n";
    let bench_cpp = "int run_bench(int a) { return scatter_add(a, 1); }\n";
    let exts = [
        extract_file("mlx/ops.h", ops_h),
        extract_file("mlx/ops.cpp", ops_cpp),
        extract_file("benchmarks/cpp/single_ops.cpp", bench_cpp),
    ];
    let pair_res = resolve_extractions(&exts);
    assert!(
        exts[0]
            .symbols
            .iter()
            .any(|s| s.qualified_name == "mlx/ops.h::mlx.core.scatter_add"),
        "precondition: ops.h must declare mlx/ops.h::mlx.core.scatter_add: {:?}",
        exts[0]
            .symbols
            .iter()
            .map(|s| (&s.name, &s.qualified_name, s.kind))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        calls_from(&pair_res, "benchmarks/cpp/single_ops.cpp"),
        vec![(
            "benchmarks/cpp/single_ops.cpp::run_bench".to_string(),
            "mlx/ops.cpp::mlx.core.scatter_add".to_string(),
            "UniqueGlobal".to_string(),
        )],
        "NIT-2: .h + unique .cpp pair must collapse to UniqueGlobal in global_candidates; ops_h={:?} ops_cpp={:?} unresolved={:?}",
        exts[0]
            .symbols
            .iter()
            .map(|s| (&s.name, &s.qualified_name, s.kind))
            .collect::<Vec<_>>(),
        exts[1]
            .symbols
            .iter()
            .map(|s| (&s.name, &s.qualified_name, s.kind))
            .collect::<Vec<_>>(),
        unresolved_from(&pair_res, "benchmarks/cpp/single_ops.cpp", "scatter_add"),
    );

    // 2. Two `.cpp` definitions stay strictly AmbiguousGlobal.
    let ops_cpu = "namespace mlx::core { int scatter_add(int a, int b) { return a + b; } }\n";
    let ops_metal = "namespace mlx::core { int scatter_add(int a, int b) { return a - b; } }\n";
    let two_cpp_res = resolve(&[
        ("mlx/ops.h", ops_h),
        ("mlx/ops_cpu.cpp", ops_cpu),
        ("mlx/ops_metal.cpp", ops_metal),
        ("benchmarks/cpp/single_ops.cpp", bench_cpp),
    ]);
    assert!(
        calls_from(&two_cpp_res, "benchmarks/cpp/single_ops.cpp").is_empty(),
        "NIT-2: two .cpp definitions must stay AmbiguousGlobal"
    );
    let two_cpp_rows =
        unresolved_from(&two_cpp_res, "benchmarks/cpp/single_ops.cpp", "scatter_add");
    assert_eq!(two_cpp_rows.len(), 1);
    assert!(
        matches!(
            two_cpp_rows[0].resolution.as_ref(),
            Resolution::AmbiguousGlobal { .. }
        ),
        "expected AmbiguousGlobal for 2 .cpp defs, got {:?}",
        two_cpp_rows[0].resolution
    );

    // 3. Two headers with no non-header definition stay strictly AmbiguousGlobal.
    let h1 = "namespace mlx::core { inline int hdr_only(int a) { return a; } }\n";
    let h2 = "namespace mlx::core { inline int hdr_only(int a) { return a + 1; } }\n";
    let hdr_caller = "int run_hdr(int a) { return hdr_only(a); }\n";
    let two_hdr_res = resolve(&[
        ("mlx/a.h", h1),
        ("mlx/b.hpp", h2),
        ("benchmarks/cpp/hdr_caller.cpp", hdr_caller),
    ]);
    assert!(
        calls_from(&two_hdr_res, "benchmarks/cpp/hdr_caller.cpp").is_empty(),
        "NIT-2: two headers with no unique impl must stay AmbiguousGlobal"
    );
    let two_hdr_rows = unresolved_from(&two_hdr_res, "benchmarks/cpp/hdr_caller.cpp", "hdr_only");
    assert_eq!(two_hdr_rows.len(), 1);
    assert!(
        matches!(
            two_hdr_rows[0].resolution.as_ref(),
            Resolution::AmbiguousGlobal { .. }
        ),
        "expected AmbiguousGlobal for 2 headers only, got {:?}",
        two_hdr_rows[0].resolution
    );

    // 4. Mixed kinds (Function in `.h` + Method in `.cpp`) stay strictly AmbiguousGlobal.
    let fn_h = "inline int mix_op(int x) { return x; }\n";
    let method_cpp = "class Box { public: int mix_op(int x) { return x; } };\n";
    let mix_caller = "int run_mix(int x) { return mix_op(x); }\n";
    let mix_res = resolve(&[
        ("inc/mix.h", fn_h),
        ("src/mix.cpp", method_cpp),
        ("app/caller.cpp", mix_caller),
    ]);
    assert!(
        calls_from(&mix_res, "app/caller.cpp").is_empty(),
        "NIT-2: mixed Function + Method must stay AmbiguousGlobal"
    );
    let mix_rows = unresolved_from(&mix_res, "app/caller.cpp", "mix_op");
    assert_eq!(mix_rows.len(), 1);
    assert!(
        matches!(
            mix_rows[0].resolution.as_ref(),
            Resolution::AmbiguousGlobal { .. }
        ),
        "expected AmbiguousGlobal for mixed kinds, got {:?}",
        mix_rows[0].resolution
    );

    // 5. Plain-C `.c` calling a `.h` + `.cpp` `Method` pair is STILL declined by
    //    `plain_c_caller_declines_method`, while a C++ caller binds the `.cpp` method.
    let widget_h = "class Widget { public: int paint() { return 0; } };\n";
    let widget_cpp = "int Widget::paint() { return 7; }\n";
    let plain_c = "int c_entry(void) { return paint(); }\n";
    let cpp_caller = "class Holder { public: int go() { return paint(); } };\n";
    let gate_exts = [
        extract_file("inc/widget.h", widget_h),
        extract_file("src/widget.cpp", widget_cpp),
        extract_file("c/plain.c", plain_c),
        extract_file("cpp/holder.cpp", cpp_caller),
    ];
    assert!(
        gate_exts[0]
            .symbols
            .iter()
            .any(|s| s.qualified_name == "inc/widget.h::Widget.paint"),
        "precondition: widget.h must declare inc/widget.h::Widget.paint"
    );
    assert!(
        gate_exts[1]
            .symbols
            .iter()
            .any(|s| s.qualified_name == "src/widget.cpp::Widget.paint"),
        "precondition: widget.cpp must define src/widget.cpp::Widget.paint"
    );
    let gate_res = resolve_extractions(&gate_exts);
    assert!(
        calls_from(&gate_res, "c/plain.c").is_empty(),
        "NIT-2: plain-C .c caller must STILL decline collapsed .h+.cpp Method via plain_c_caller_declines_method"
    );
    assert_eq!(
        calls_from(&gate_res, "cpp/holder.cpp"),
        vec![(
            "cpp/holder.cpp::Holder.go".to_string(),
            "src/widget.cpp::Widget.paint".to_string(),
            "UniqueGlobal".to_string(),
        )],
        "NIT-2: C++ caller binds collapsed .h+.cpp Method to src/widget.cpp::Widget.paint"
    );
}

/// C Regression #1 (#60/#61):
/// - (a) `struct CURLMsg { int x; }; typedef struct CURLMsg CURLMsg;` yields 1
///   `Struct` node and resolves cross-file `Type` refs at `UniqueGlobal`.
/// - (b) forward `typedef struct Foo Foo; struct Foo { int x; };` yields 1
///   `Struct` node and resolves cross-file `Type` refs at `UniqueGlobal`.
/// - (c) cross-file `typedef struct curl_mime curl_mime;` in `curl.h` +
///   `struct curl_mime { int x; };` in `mime.h` resolves cross-file `Type` refs
///   to `mime.h::curl_mime` at `UniqueGlobal`.
/// - (d) `#if A / typedef uint32_t H; / #else / typedef unsigned int H; / #endif`
///   resolves cross-file `Type` refs to `H` at `UniqueGlobal`.
#[test]
fn c_struct_self_typedef_and_ifdef_typedefs_resolve_type_refs_at_unique_global() {
    let multi_h = concat!(
        "struct CURLMsg { int x; };\n",
        "typedef struct CURLMsg CURLMsg;\n",
    );
    let fwd_h = concat!("typedef struct Foo Foo;\n", "struct Foo { int x; };\n",);
    let curl_h = "typedef struct curl_mime curl_mime;\n";
    let mime_h = "struct curl_mime { int x; };\n";
    let xxhash_h = concat!(
        "#if defined(A)\n",
        "  typedef unsigned int XXH32_hash_t;\n",
        "#else\n",
        "  typedef unsigned long XXH32_hash_t;\n",
        "#endif\n",
    );
    let user_c = concat!(
        "int use_types(CURLMsg *m, Foo *f, curl_mime *cm, XXH32_hash_t h) {\n",
        "  return m && f && cm && h ? 1 : 0;\n",
        "}\n",
    );
    let result = resolve(&[
        ("include/curl/multi.h", multi_h),
        ("compress/fwd.h", fwd_h),
        ("include/curl/curl.h", curl_h),
        ("lib/mime.h", mime_h),
        ("common/xxhash.h", xxhash_h),
        ("src/user.c", user_c),
    ]);

    let refs: Vec<(String, String, String)> = result
        .edges
        .iter()
        .filter(|e| e.edge_kind == EdgeKind::References && e.source_file == "src/user.c")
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

    for (expected_file, expected_sym) in [
        ("include/curl/multi.h", "include/curl/multi.h::CURLMsg"),
        ("compress/fwd.h", "compress/fwd.h::Foo"),
        ("lib/mime.h", "lib/mime.h::curl_mime"),
        ("common/xxhash.h", "common/xxhash.h::XXH32_hash_t"),
    ] {
        assert!(
            refs.iter().any(|(f, s, r)| {
                f == expected_file && s == expected_sym && r == "UniqueGlobal"
            }),
            "expected UniqueGlobal Reference to {expected_sym}, got refs={refs:?}"
        );
    }
}

/// `zstd-jni` `xxhash.h` regression: when `#if`/`#elif`/`#else` `typedef ... XXH32_hash_t`
/// branches coexist with a same-named `Function` (`XXH32_hash_t`) in the same
/// header, every same-file `Type` reference to `XXH32_hash_t` must resolve at
/// `SameFile` to the canonical `typedef.XXH32_hash_t` symbol (not abstain due
/// to the `Function` namesake or split identity).
#[test]
fn c_ifdef_typedef_same_file_type_refs_resolve_despite_callable_namesake() {
    let xxhash_h = concat!(
        "#if defined(A)\n",
        "typedef unsigned int XXH32_hash_t;\n",
        "#elif defined(B)\n",
        "typedef unsigned long XXH32_hash_t;\n",
        "#else\n",
        "typedef unsigned short XXH32_hash_t;\n",
        "#endif\n",
        "typedef struct { XXH32_hash_t total; XXH32_hash_t seed; } XXH32_state_t;\n",
        "int XXH32_hash_t(int x) { return x; }\n",
        "XXH32_hash_t helper(XXH32_hash_t s) { return s; }\n",
    );
    let user_c = "XXH32_hash_t use_hash(XXH32_hash_t h) { return h; }\n";
    let result = resolve(&[("common/xxhash.h", xxhash_h), ("src/user.c", user_c)]);

    let same_file_refs: Vec<_> = result
        .edges
        .iter()
        .filter(|e| {
            e.edge_kind == EdgeKind::References
                && e.source_file == "common/xxhash.h"
                && e.target_symbol == "common/xxhash.h::typedef.XXH32_hash_t"
        })
        .collect();
    assert!(
        same_file_refs.len() >= 2,
        "expected SameFile Type refs to common/xxhash.h::typedef.XXH32_hash_t, got edges={:?} unresolved={:?}",
        result.edges,
        result.unresolved
    );
    assert!(
        same_file_refs.iter().all(|e| matches!(
            e.resolution.as_ref().map(|r| r.kind().label()),
            Some("SameFile")
        )),
        "expected SameFile resolution for xxhash.h type refs, got {same_file_refs:?}"
    );
    let cross_file_refs: Vec<_> = result
        .edges
        .iter()
        .filter(|e| {
            e.edge_kind == EdgeKind::References
                && e.source_file == "src/user.c"
                && e.target_symbol == "common/xxhash.h::typedef.XXH32_hash_t"
        })
        .collect();
    assert!(
        !cross_file_refs.is_empty(),
        "expected cross-file UniqueGlobal Type ref to typedef.XXH32_hash_t, got {:?}",
        result.edges
    );
}
