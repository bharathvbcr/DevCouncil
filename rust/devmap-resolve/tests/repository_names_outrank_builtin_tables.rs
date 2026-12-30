//! The C and PowerShell builtin tables label what a repository does not declare.
//! A name it does declare binds as any other name does.

use devmap_extract::extract_file;
use devmap_extract::model::{EdgeKind, Extraction};
use devmap_resolve::model::{ResolutionResult, UnresolvedClass};
use devmap_resolve::Resolver;

fn resolve(files: &[(&str, String)]) -> ResolutionResult {
    let extractions: Vec<Extraction> = files
        .iter()
        .map(|(path, source)| extract_file(path, source))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    resolver.resolve_all(&extractions).unwrap()
}

/// `(kind, target file, target)` of every call and reference out of `from`.
fn edges(result: &ResolutionResult, from: &str) -> Vec<(EdgeKind, String, String)> {
    let mut found: Vec<_> = result
        .edges
        .iter()
        .filter(|e| {
            e.source_file == from && matches!(e.edge_kind, EdgeKind::Calls | EdgeKind::References)
        })
        .map(|e| (e.edge_kind, e.target_file.clone(), e.target_symbol.clone()))
        .collect();
    found.sort_by_key(|edge| format!("{edge:?}"));
    found
}

/// The fixture written with a table name binds exactly as with a plain one.
#[track_caller]
fn binds_like_a_plain_name(name: &str, files: &[(&str, &str)], from: &str) {
    let with = |name: &str| {
        let files: Vec<(&str, String)> = files
            .iter()
            .map(|(path, source)| (*path, source.replace("NAME", name)))
            .collect();
        edges(&resolve(&files), from)
    };
    let plain = with("zz_plain");
    assert!(!plain.is_empty(), "the control binds nothing");
    let plain: Vec<_> = plain
        .into_iter()
        .map(|(kind, file, symbol)| (kind, file, symbol.replace("zz_plain", name)))
        .collect();
    assert_eq!(with(name), plain, "{name}");
}

#[track_caller]
fn class_of(result: &ResolutionResult, callee: &str) -> UnresolvedClass {
    let classes: Vec<_> = result
        .unresolved
        .iter()
        .filter(|row| row.callee_name == callee)
        .map(|row| row.class.clone())
        .collect();
    assert!(!classes.is_empty(), "no row for {callee}");
    assert!(classes.iter().all(|c| *c == classes[0]), "{classes:?}");
    classes[0].clone()
}

#[test]
fn a_repository_c_function_with_a_libc_name_keeps_its_callers() {
    for name in ["log", "remove", "memcpy", "link", "signal"] {
        binds_like_a_plain_name(
            name,
            &[
                ("src/lib.h", "void NAME(int x);\n"),
                (
                    "src/lib.c",
                    "#include \"lib.h\"\nvoid NAME(int x) { (void)x; }\n",
                ),
                (
                    "src/main.c",
                    "#include \"lib.h\"\nint main(void) { NAME(1); return 0; }\n",
                ),
            ],
            "src/main.c",
        );
        binds_like_a_plain_name(
            name,
            &[
                ("a.m", "void NAME(void) { }\n"),
                ("b.m", "void go(void) { NAME(); }\n"),
            ],
            "b.m",
        );
    }
    binds_like_a_plain_name(
        "poll",
        &[
            ("q.h", "static inline int NAME(int x) { return x; }\n"),
            (
                "main.c",
                "#include \"q.h\"\nint main(void) { return NAME(1); }\n",
            ),
        ],
        "main.c",
    );
}

#[test]
fn a_repository_type_with_a_libc_function_name_keeps_its_uses() {
    binds_like_a_plain_name(
        "link",
        &[
            ("link.h", "struct NAME { int x; };\n"),
            (
                "main.c",
                "#include \"link.h\"\nint use(struct NAME *l) { return l->x; }\n",
            ),
        ],
        "main.c",
    );
    binds_like_a_plain_name(
        "signal",
        &[
            ("s.hpp", "class NAME { public: NAME(); int x; };\n"),
            (
                "main.cpp",
                "#include \"s.hpp\"\nint use(NAME *s) { NAME *n = new NAME(); return s->x; }\n",
            ),
        ],
        "main.cpp",
    );
}

#[test]
fn a_repository_powershell_function_with_a_cmdlet_name_keeps_its_callers() {
    binds_like_a_plain_name(
        "Get-Service",
        &[
            ("lib.psm1", "function NAME { return 1 }\n"),
            (
                "main.ps1",
                "Import-Module ./lib.psm1\nfunction Go { NAME }\n",
            ),
        ],
        "main.ps1",
    );
}

#[test]
fn a_name_the_repository_does_not_declare_is_still_a_builtin() {
    let c = resolve(&[(
        "main.c",
        "int main(void) { printf(\"x\"); return 0; }\n".to_string(),
    )]);
    assert_eq!(class_of(&c, "printf"), UnresolvedClass::Builtin);
    let ps = resolve(&[("main.ps1", "function Go { Get-Content ./x }\n".to_string())]);
    let content = ps
        .unresolved
        .iter()
        .find(|row| row.callee_name.eq_ignore_ascii_case("get-content"))
        .expect("a row for the cmdlet");
    assert_eq!(content.class, UnresolvedClass::Builtin);
}

/// Two declarations of `log` leave the call open: which one is meant is a
/// question about this repository, not an expected miss.
#[test]
fn an_ambiguous_repository_name_is_not_filed_as_a_builtin() {
    let result = resolve(&[
        ("a.c", "void log(int x) { }\n".to_string()),
        ("b.c", "void log(int x) { }\n".to_string()),
        (
            "main.c",
            "int main(void) { log(1); return 0; }\n".to_string(),
        ),
    ]);
    assert!(edges(&result, "main.c").is_empty());
    assert_eq!(class_of(&result, "log"), UnresolvedClass::Unresolved);
}

/// A type is not what the C table of functions names.
#[test]
fn a_type_with_a_libc_function_name_is_not_a_builtin() {
    let result = resolve(&[(
        "main.c",
        "int use(struct link *l) { return 0; }\n".to_string(),
    )]);
    assert_eq!(class_of(&result, "link"), UnresolvedClass::NoNamesake);
}

/// `using namespace ext;` over an unindexed namespace may supply the name, so a
/// repository namesake is not assumed, whether or not libc has the name.
#[test]
fn an_external_using_directive_keeps_a_libc_name_open() {
    for name in ["log", "zz_plain"] {
        let result = resolve(&[
            (
                "lib.cpp",
                format!("namespace own {{ void {name}(int x) {{ }} }}\n"),
            ),
            (
                "main.cpp",
                format!("using namespace ext;\nint go() {{ {name}(1); return 0; }}\n"),
            ),
        ]);
        assert!(
            edges(&result, "main.cpp").is_empty(),
            "{name}: {:?}",
            edges(&result, "main.cpp")
        );
        assert_eq!(
            class_of(&result, name),
            UnresolvedClass::External {
                module: "ext".to_string()
            },
            "{name}"
        );
    }
}

/// PowerShell command names have no letter case, in the cmdlet table and in a
/// repository's own functions alike.
#[test]
fn a_powershell_function_is_found_in_any_letter_case() {
    let call = |name: &str| format!("Import-Module ./lib.psm1\nfunction Go {{ {name} }}\n");
    let declare = |name: &str| format!("function {name} {{ return 1 }}\n");
    for (declared, called) in [
        ("get-service", "Get-Service"),
        ("Get-Service", "GET-SERVICE"),
        ("Invoke-Thing", "invoke-thing"),
    ] {
        let across = resolve(&[("lib.psm1", declare(declared)), ("main.ps1", call(called))]);
        let bound = |file: &str| {
            vec![(
                EdgeKind::Calls,
                file.to_string(),
                format!("{file}::{declared}"),
            )]
        };
        assert_eq!(edges(&across, "main.ps1"), bound("lib.psm1"), "{called}");
        let within = resolve(&[("main.ps1", declare(declared) + &call(called))]);
        assert_eq!(edges(&within, "main.ps1"), bound("main.ps1"), "{called}");
    }
    // Two files declare it: the call is open, and that is not an expected miss.
    let open = resolve(&[
        ("a.psm1", declare("get-service")),
        ("b.psm1", declare("Get-service")),
        ("main.ps1", call("Get-Service")),
    ]);
    assert!(edges(&open, "main.ps1").is_empty());
    assert_eq!(class_of(&open, "Get-Service"), UnresolvedClass::Unresolved);
}
