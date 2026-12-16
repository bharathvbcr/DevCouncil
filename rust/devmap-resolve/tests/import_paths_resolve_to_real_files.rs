//! An extracted specifier that resolves to nothing is worth nothing.
//!
//! W0.3 move 2 gave thirteen more languages import extraction, but
//! `unwired_candidates` asks whether a file has an inbound `Imports` **edge**,
//! and an edge needs a target. Extraction without resolution would have moved
//! the failure one stage later and left the answer the same: every C header,
//! every Java class, every Ruby helper still reported as imported by nothing.
//!
//! Every test here fails against the pre-change tree in the way that matters —
//! no edge at all — and each goes through `Resolver::resolve_all`, which is the
//! path a build takes.

use devmap_extract::extract_file;
use devmap_extract::model::{EdgeKind, Extraction};
use devmap_resolve::Resolver;

/// The `Imports` edges a corpus produces, as `(source, target)` pairs.
fn import_edges(files: &[(&str, &str)]) -> Vec<(String, String)> {
    let extractions: Vec<Extraction> = files
        .iter()
        .map(|(path, source)| extract_file(path, source))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolved = resolver.resolve_all(&extractions).unwrap();
    let mut edges: Vec<(String, String)> = resolved
        .edges
        .iter()
        .filter(|edge| edge.edge_kind == EdgeKind::Imports)
        .map(|edge| (edge.source_file.clone(), edge.target_file.clone()))
        .collect();
    edges.sort();
    edges.dedup();
    edges
}

fn assert_imports(files: &[(&str, &str)], expected: &[(&str, &str)]) {
    let found = import_edges(files);
    let mut want: Vec<(String, String)> = expected
        .iter()
        .map(|(a, b)| ((*a).to_string(), (*b).to_string()))
        .collect();
    want.sort();
    assert_eq!(found, want, "import edges");
}

#[test]
fn a_c_include_resolves_to_the_header_beside_it() {
    assert_imports(
        &[
            (
                "src/main.c",
                "#include \"util.h\"\nint main(void){return 0;}\n",
            ),
            ("src/util.h", "int helper(void);\n"),
        ],
        &[("src/main.c", "src/util.h")],
    );
}

/// The header is not beside the caller and the include path is not written in
/// the source — which is the ordinary shape of a CMake project.
#[test]
fn a_c_include_resolves_through_an_include_root() {
    assert_imports(
        &[
            (
                "src/main.c",
                "#include \"core/widget.h\"\nint main(void){return 0;}\n",
            ),
            ("include/core/widget.h", "void widget(void);\n"),
        ],
        &[("src/main.c", "include/core/widget.h")],
    );
}

/// Two headers of the same name and no path that distinguishes them: the
/// basename rung abstains rather than picking one.
#[test]
fn an_ambiguous_header_basename_produces_no_edge() {
    assert_imports(
        &[
            (
                "src/main.c",
                "#include \"util.h\"\nint main(void){return 0;}\n",
            ),
            ("a/util.h", "int a(void);\n"),
            ("b/util.h", "int b(void);\n"),
        ],
        &[],
    );
}

#[test]
fn a_system_header_that_matches_nothing_produces_no_edge() {
    assert_imports(
        &[(
            "src/main.c",
            "#include <stdio.h>\nint main(void){return 0;}\n",
        )],
        &[],
    );
}

#[test]
fn a_java_import_resolves_through_the_maven_source_root() {
    assert_imports(
        &[
            (
                "src/main/java/app/App.java",
                "package app;\n\nimport com.foo.Bar;\n\nclass App {}\n",
            ),
            (
                "src/main/java/com/foo/Bar.java",
                "package com.foo;\n\npublic class Bar {}\n",
            ),
        ],
        &[(
            "src/main/java/app/App.java",
            "src/main/java/com/foo/Bar.java",
        )],
    );
}

/// A wildcard import depends on every file in the package, so every one gets an
/// edge. Truncating the list would leave the files past the cut reported as
/// imported by nothing — a bound turning into a false finding.
#[test]
fn a_java_wildcard_import_reaches_every_file_in_the_package() {
    assert_imports(
        &[
            (
                "src/main/java/app/App.java",
                "package app;\n\nimport com.foo.*;\n\nclass App {}\n",
            ),
            (
                "src/main/java/com/foo/Bar.java",
                "package com.foo;\n\npublic class Bar {}\n",
            ),
            (
                "src/main/java/com/foo/Baz.java",
                "package com.foo;\n\npublic class Baz {}\n",
            ),
        ],
        &[
            (
                "src/main/java/app/App.java",
                "src/main/java/com/foo/Bar.java",
            ),
            (
                "src/main/java/app/App.java",
                "src/main/java/com/foo/Baz.java",
            ),
        ],
    );
}

#[test]
fn a_kotlin_import_resolves_through_its_source_root() {
    assert_imports(
        &[
            (
                "src/main/kotlin/app/App.kt",
                "package app\n\nimport com.foo.Bar\n\nfun main() {}\n",
            ),
            (
                "src/main/kotlin/com/foo/Bar.kt",
                "package com.foo\n\nclass Bar\n",
            ),
        ],
        &[(
            "src/main/kotlin/app/App.kt",
            "src/main/kotlin/com/foo/Bar.kt",
        )],
    );
}

#[test]
fn a_ruby_require_relative_resolves_beside_the_file() {
    assert_imports(
        &[
            (
                "app/main.rb",
                "require_relative 'helper'\n\ndef run; 1; end\n",
            ),
            ("app/helper.rb", "def help; 2; end\n"),
        ],
        &[("app/main.rb", "app/helper.rb")],
    );
}

#[test]
fn a_ruby_require_resolves_through_lib() {
    assert_imports(
        &[
            ("bin/run.rb", "require 'app/helper'\n"),
            ("lib/app/helper.rb", "def help; 2; end\n"),
        ],
        &[("bin/run.rb", "lib/app/helper.rb")],
    );
}

#[test]
fn a_php_use_resolves_under_psr4_and_a_require_resolves_as_a_path() {
    assert_imports(
        &[
            (
                "src/App.php",
                "<?php\nnamespace App;\n\nuse App\\Foo\\Bar;\nrequire_once 'lib/util.php';\n\nclass App {}\n",
            ),
            ("src/App/Foo/Bar.php", "<?php\nnamespace App\\Foo;\nclass Bar {}\n"),
            ("lib/util.php", "<?php\nfunction util() { return 1; }\n"),
        ],
        &[
            ("src/App.php", "lib/util.php"),
            ("src/App.php", "src/App/Foo/Bar.php"),
        ],
    );
}

#[test]
fn a_lua_require_resolves_a_dotted_module_path() {
    assert_imports(
        &[
            ("src/main.lua", "local u = require(\"app.util\")\n"),
            (
                "src/app/util.lua",
                "return { f = function() return 1 end }\n",
            ),
        ],
        &[("src/main.lua", "src/app/util.lua")],
    );
}

#[test]
fn a_nix_import_resolves_a_directory_to_its_default() {
    assert_imports(
        &[
            ("default.nix", "let lib = import ./lib; in lib\n"),
            ("lib/default.nix", "{ x = 1; }\n"),
        ],
        &[("default.nix", "lib/default.nix")],
    );
}

#[test]
fn a_solidity_import_resolves_a_relative_path() {
    assert_imports(
        &[
            (
                "contracts/Token.sol",
                "pragma solidity ^0.8.0;\nimport \"./Ownable.sol\";\ncontract Token {}\n",
            ),
            (
                "contracts/Ownable.sol",
                "pragma solidity ^0.8.0;\ncontract Ownable {}\n",
            ),
        ],
        &[("contracts/Token.sol", "contracts/Ownable.sol")],
    );
}

#[test]
fn an_erlang_include_resolves_through_the_include_directory() {
    assert_imports(
        &[
            (
                "src/app.erl",
                "-module(app).\n-include(\"records.hrl\").\nrun() -> ok.\n",
            ),
            ("include/records.hrl", "-record(r, {a}).\n"),
        ],
        &[("src/app.erl", "include/records.hrl")],
    );
}

#[test]
fn a_dart_package_import_resolves_under_lib() {
    assert_imports(
        &[
            (
                "lib/app.dart",
                "import 'package:app/helper.dart';\nvoid main() {}\n",
            ),
            ("lib/helper.dart", "int help() => 1;\n"),
        ],
        &[("lib/app.dart", "lib/helper.dart")],
    );
}

#[test]
fn a_terraform_module_source_reaches_every_tf_file_in_the_directory() {
    assert_imports(
        &[
            (
                "main.tf",
                "module \"vpc\" {\n  source = \"./modules/vpc\"\n}\n",
            ),
            (
                "modules/vpc/main.tf",
                "resource \"aws_vpc\" \"v\" {\n  cidr = \"10.0.0.0/16\"\n}\n",
            ),
            (
                "modules/vpc/outputs.tf",
                "output \"id\" {\n  value = 1\n}\n",
            ),
        ],
        &[
            ("main.tf", "modules/vpc/main.tf"),
            ("main.tf", "modules/vpc/outputs.tf"),
        ],
    );
}

/// A registry address is not a path, and must not resolve against a
/// same-named local directory.
#[test]
fn a_terraform_registry_source_produces_no_edge() {
    assert_imports(
        &[
            (
                "main.tf",
                "module \"consul\" {\n  source = \"hashicorp/consul/aws\"\n}\n",
            ),
            (
                "hashicorp/consul/aws/main.tf",
                "output \"x\" {\n  value = 1\n}\n",
            ),
        ],
        &[],
    );
}

#[test]
fn a_cfml_include_resolves_to_its_template() {
    assert_imports(
        &[
            ("index.cfm", "<cfinclude template=\"header.cfm\">\n"),
            ("header.cfm", "<cfoutput>hi</cfoutput>\n"),
        ],
        &[("index.cfm", "header.cfm")],
    );
}

#[test]
fn a_scala_import_resolves_through_its_source_root() {
    assert_imports(
        &[
            (
                "src/main/scala/app/App.scala",
                "package app\n\nimport foo.bar.Baz\n\nobject App\n",
            ),
            (
                "src/main/scala/foo/bar/Baz.scala",
                "package foo.bar\n\nclass Baz\n",
            ),
        ],
        &[(
            "src/main/scala/app/App.scala",
            "src/main/scala/foo/bar/Baz.scala",
        )],
    );
}

#[test]
fn a_pascal_uses_clause_resolves_a_dotted_unit() {
    assert_imports(
        &[
            (
                "src/App.pas",
                "unit App;\n\ninterface\n\nuses App.Helpers;\n\nimplementation\n\nend.\n",
            ),
            (
                "src/App.Helpers.pas",
                "unit App.Helpers;\n\ninterface\n\nimplementation\n\nend.\n",
            ),
        ],
        &[("src/App.pas", "src/App.Helpers.pas")],
    );
}

#[test]
fn an_r_source_resolves_beside_the_script() {
    assert_imports(
        &[
            ("R/main.R", "library(dplyr)\nsource(\"helpers.R\")\n"),
            ("R/helpers.R", "help_fn <- function(x) x\n"),
        ],
        &[("R/main.R", "R/helpers.R")],
    );
}

/// The relative-only rule: `./util.h` must not match a root-level `util.h`.
///
/// Without it a specifier the author wrote as relative could be claimed by a
/// same-named file elsewhere, which is a confidently wrong edge rather than a
/// missing one.
#[test]
fn a_relative_specifier_is_not_resolved_against_the_repository_root() {
    assert_imports(
        &[
            (
                "src/deep/main.c",
                "#include \"./util.h\"\nint main(void){return 0;}\n",
            ),
            ("util.h", "int root(void);\n"),
            ("src/deep/other.c", "int other(void){return 0;}\n"),
        ],
        &[],
    );
}

// ---------------------------------------------------------------------------
// Rust `mod`. Found by measuring this repository rather than by auditing the
// capability table: Rust already declared `IMPORTS` for `use`, so every check
// that asked "does this language extract imports" answered yes while the
// statement that names a file had no handler. Before the fix, thirty-odd
// `langdecl/*.rs` and `langcalls/*.rs` modules — each declared by a `mod` line
// in its own parent — were reported as unwired candidates.
// ---------------------------------------------------------------------------

#[test]
fn a_rust_mod_declaration_wires_the_file_it_declares() {
    assert_imports(
        &[
            ("src/lib.rs", "pub mod parser;\n\npub fn run() {}\n"),
            ("src/parser.rs", "pub fn parse() {}\n"),
        ],
        &[("src/lib.rs", "src/parser.rs")],
    );
}

#[test]
fn a_rust_mod_declaration_resolves_a_directory_module() {
    assert_imports(
        &[
            ("src/lib.rs", "pub mod parser;\n"),
            ("src/parser/mod.rs", "pub fn parse() {}\n"),
        ],
        &[("src/lib.rs", "src/parser/mod.rs")],
    );
}

#[test]
fn a_rust_path_attribute_resolves_to_the_file_it_names() {
    assert_imports(
        &[
            (
                "src/lib.rs",
                "#[path = \"generated/tables.rs\"]\nmod tables;\n",
            ),
            ("src/generated/tables.rs", "pub const N: u8 = 1;\n"),
        ],
        &[("src/lib.rs", "src/generated/tables.rs")],
    );
}

/// The nested case: `mod a { mod b; }` declares `a/b.rs`, one directory deeper.
#[test]
fn a_nested_rust_mod_resolves_one_directory_deeper() {
    assert_imports(
        &[
            ("src/lib.rs", "pub mod outer {\n    pub mod inner;\n}\n"),
            ("src/outer/inner.rs", "pub fn f() {}\n"),
        ],
        &[("src/lib.rs", "src/outer/inner.rs")],
    );
}

#[test]
fn php_dir_and_dirname_file_requires_resolve_relative_to_importing_dir() {
    assert_imports(
        &[
            (
                "src/sub/main.php",
                "<?php\nrequire __DIR__ . '/util.php';\nrequire_once dirname(__FILE__) . '/helper.php';\n",
            ),
            ("src/sub/util.php", "<?php\nfunction util() {}\n"),
            ("src/sub/helper.php", "<?php\nfunction helper() {}\n"),
            ("util.php", "<?php\nfunction root_util() {}\n"),
        ],
        &[
            ("src/sub/main.php", "src/sub/helper.php"),
            ("src/sub/main.php", "src/sub/util.php"),
        ],
    );
}

#[test]
fn composer_psr4_multi_dir_and_grouped_use_resolve_to_real_files() {
    use devmap_extract::{
        ComposerAutoloadEntry, ComposerAutoloadStandard, ComposerManifest, ProjectManifests,
    };

    let files = [
        (
            "src/App.php",
            "<?php\nnamespace App;\n\nuse App\\Foo\\Bar;\nuse App\\Legacy\\OldSvc as Old;\nuse App\\Services\\{Billing, Notifier as Notify};\n",
        ),
        ("src/Foo/Bar.php", "<?php\nnamespace App\\Foo;\nclass Bar {}\n"),
        (
            "legacy/Legacy/OldSvc.php",
            "<?php\nnamespace App\\Legacy;\nclass OldSvc {}\n",
        ),
        (
            "src/Services/Billing.php",
            "<?php\nnamespace App\\Services;\nclass Billing {}\n",
        ),
        (
            "legacy/Services/Billing.php",
            "<?php\nnamespace App\\Services;\nclass Billing {}\n",
        ),
        (
            "src/Services/Notifier.php",
            "<?php\nnamespace App\\Services;\nclass Notifier {}\n",
        ),
    ];

    let manifests = ProjectManifests {
        composer_manifests: vec![ComposerManifest {
            dir: String::new(),
            entries: vec![ComposerAutoloadEntry {
                prefix: "App\\".to_string(),
                paths: vec!["src".to_string(), "legacy".to_string()],
                standard: ComposerAutoloadStandard::Psr4,
            }],
        }],
        ..ProjectManifests::default()
    };

    let extractions: Vec<_> = files
        .iter()
        .map(|(path, source)| devmap_extract::extract_file(path, source))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_project_manifests(&manifests);
    resolver.index_extractions(&extractions);
    let result = resolver.resolve_all(&extractions).unwrap();

    let mut edges: Vec<(String, String)> = result
        .edges
        .into_iter()
        .filter(|edge| edge.edge_kind == EdgeKind::Imports)
        .map(|edge| (edge.source_file, edge.target_file))
        .collect();
    edges.sort();
    edges.dedup();

    assert_eq!(
        edges,
        vec![
            (
                "src/App.php".to_string(),
                "legacy/Legacy/OldSvc.php".to_string()
            ),
            ("src/App.php".to_string(), "src/Foo/Bar.php".to_string()),
            (
                "src/App.php".to_string(),
                "src/Services/Billing.php".to_string()
            ),
            (
                "src/App.php".to_string(),
                "src/Services/Notifier.php".to_string()
            ),
        ],
        "PSR-4 multi-dir array must probe src/ before legacy/ and resolve grouped/aliased imports"
    );
}

#[test]
fn composer_manifest_discovery_records_psr4_psr0_and_malformed_refusals() {
    let root = std::env::temp_dir().join(format!("devmap-composer-collect-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("packages/broken")).unwrap();
    std::fs::create_dir_all(root.join("src/Services")).unwrap();
    std::fs::create_dir_all(root.join("old/Legacy")).unwrap();

    std::fs::write(
        root.join("composer.json"),
        r#"{
            "autoload": {
                "psr-4": { "App\\": "src/" },
                "psr-0": { "Legacy_": "old/" }
            }
        }"#,
    )
    .unwrap();
    std::fs::write(root.join("packages/broken/composer.json"), "{ invalid json").unwrap();

    let manifests = devmap_extract::collect_project_manifests(&root).unwrap();
    assert!(manifests.examined.contains("composer.json"));
    assert!(manifests.examined.contains("packages/broken/composer.json"));
    assert_eq!(manifests.composer_manifests.len(), 1);
    assert!(
        manifests
            .refusals
            .iter()
            .any(|(path, _)| path == "packages/broken/composer.json"),
        "malformed composer.json must be recorded in refusals: {:?}",
        manifests.refusals
    );

    let files = [
        (
            "src/Index.php",
            "<?php\nuse App\\Services\\Billing;\nuse Legacy_Helper;\n",
        ),
        (
            "src/Services/Billing.php",
            "<?php\nnamespace App\\Services;\nclass Billing {}\n",
        ),
        ("old/Legacy/Helper.php", "<?php\nclass Legacy_Helper {}\n"),
    ];
    let extractions: Vec<_> = files
        .iter()
        .map(|(path, source)| devmap_extract::extract_file(path, source))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_project_manifests(&manifests);
    resolver.index_extractions(&extractions);
    let result = resolver.resolve_all(&extractions).unwrap();

    let mut edges: Vec<(String, String)> = result
        .edges
        .into_iter()
        .filter(|edge| edge.edge_kind == EdgeKind::Imports)
        .map(|edge| (edge.source_file, edge.target_file))
        .collect();
    edges.sort();
    edges.dedup();
    assert_eq!(
        edges,
        vec![
            (
                "src/Index.php".to_string(),
                "old/Legacy/Helper.php".to_string()
            ),
            (
                "src/Index.php".to_string(),
                "src/Services/Billing.php".to_string()
            ),
        ]
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn non_c_and_non_erlang_languages_do_not_bind_external_imports_by_unique_basename() {
    let cases: &[(&str, &[(&str, &str)])] = &[
        (
            "kotlin",
            &[
                (
                    "src/main/kotlin/app/App.kt",
                    "package app\n\nimport ext.Repo\n\nfun run(r: Repo) = r.find()\n",
                ),
                (
                    "unrelated/Repo.kt",
                    "package other\n\nclass Repo {\n    fun find(): Int = 1\n}\n",
                ),
            ],
        ),
        (
            "scala",
            &[
                (
                    "src/main/scala/app/App.scala",
                    "package app\n\nimport ext.Repo\n\nobject App\n",
                ),
                (
                    "unrelated/Repo.scala",
                    "package other\n\nclass Repo\n",
                ),
            ],
        ),
        (
            "dart",
            &[
                (
                    "lib/app.dart",
                    "import 'package:ext/helper.dart';\nvoid main() {}\n",
                ),
                ("unrelated/helper.dart", "int help() => 1;\n"),
            ],
        ),
        (
            "php",
            &[
                (
                    "src/App.php",
                    "<?php\nnamespace App;\n\nuse Ext\\Repo;\nclass App {}\n",
                ),
                (
                    "unrelated/Repo.php",
                    "<?php\nnamespace Other;\nclass Repo {}\n",
                ),
            ],
        ),
        (
            "ruby",
            &[
                ("bin/run.rb", "require 'ext/helper'\n"),
                ("unrelated/helper.rb", "def help; 1; end\n"),
            ],
        ),
        (
            "lua",
            &[
                ("src/main.lua", "local u = require(\"ext.util\")\n"),
                ("unrelated/util.lua", "return { f = function() return 1 end }\n"),
            ],
        ),
        (
            "luau",
            &[
                ("src/main.luau", "local u = require(\"ext.util\")\n"),
                (
                    "unrelated/util.luau",
                    "return { f = function() return 1 end }\n",
                ),
            ],
        ),
        (
            "r",
            &[
                ("R/main.R", "source(\"ext/helpers.R\")\n"),
                ("unrelated/helpers.R", "help_fn <- function(x) x\n"),
            ],
        ),
        (
            "nix",
            &[
                ("default.nix", "let h = import <ext/helper.nix>; in h\n"),
                ("unrelated/helper.nix", "{ x = 1; }\n"),
            ],
        ),
        (
            "pascal",
            &[
                (
                    "src/App.pas",
                    "unit App;\n\ninterface\n\nuses Ext.Helpers;\n\nimplementation\n\nend.\n",
                ),
                (
                    "unrelated/Helpers.pas",
                    "unit Helpers;\n\ninterface\n\nimplementation\n\nend.\n",
                ),
            ],
        ),
        (
            "solidity",
            &[
                (
                    "contracts/Token.sol",
                    "pragma solidity ^0.8.0;\nimport \"@openzeppelin/contracts/Ownable.sol\";\ncontract Token {}\n",
                ),
                (
                    "unrelated/Ownable.sol",
                    "pragma solidity ^0.8.0;\ncontract Ownable {}\n",
                ),
            ],
        ),
        (
            "cfml",
            &[
                ("index.cfm", "<cfinclude template=\"ext/header.cfm\">\n"),
                ("unrelated/header.cfm", "<cfoutput>hi</cfoutput>\n"),
            ],
        ),
    ];

    for (lang, files) in cases {
        let extractions: Vec<Extraction> = files
            .iter()
            .map(|(path, source)| extract_file(path, source))
            .collect();
        let mut resolver = Resolver::new();
        resolver.index_extractions(&extractions);
        let resolved = resolver.resolve_all(&extractions).unwrap();

        let imports: Vec<_> = resolved
            .edges
            .iter()
            .filter(|edge| edge.edge_kind == EdgeKind::Imports)
            .collect();
        assert!(
            imports.is_empty(),
            "{lang}: external import must not bind unrelated local file by basename, got {imports:?}"
        );

        let import_scoped_calls: Vec<_> = resolved
            .edges
            .iter()
            .filter(|edge| {
                edge.edge_kind == EdgeKind::Calls
                    && edge.evidence.is_some_and(|ev| {
                        ev.kind == devmap_resolve::model::ResolutionKind::ImportScoped
                    })
            })
            .collect();
        assert!(
            import_scoped_calls.is_empty(),
            "{lang}: external import must not create ImportScoped call edges, got {import_scoped_calls:?}"
        );
    }
}

type ImportConfidenceCase<'a> = (&'a str, &'a [(&'a str, &'a str)], &'a str, &'a str);

#[test]
fn c_family_and_erlang_exact_matches_emit_import_scoped_deterministic() {
    use devmap_extract::model::Confidence;
    use devmap_resolve::model::ResolutionKind;

    let cases: &[ImportConfidenceCase<'_>] = &[
        (
            "c",
            &[
                (
                    "src/main.c",
                    "#include \"util.h\"\nint main(void){return 0;}\n",
                ),
                ("src/util.h", "int helper(void);\n"),
            ],
            "src/main.c",
            "src/util.h",
        ),
        (
            "cpp",
            &[
                (
                    "src/main.cpp",
                    "#include \"core/widget.hpp\"\nint main(){return 0;}\n",
                ),
                ("include/core/widget.hpp", "class Widget {};\n"),
            ],
            "src/main.cpp",
            "include/core/widget.hpp",
        ),
        (
            "erlang",
            &[
                (
                    "src/app.erl",
                    "-module(app).\n-include(\"records.hrl\").\nrun() -> ok.\n",
                ),
                ("include/records.hrl", "-record(r, {a}).\n"),
            ],
            "src/app.erl",
            "include/records.hrl",
        ),
    ];

    for (lang, files, src, dst) in cases {
        let extractions: Vec<Extraction> = files
            .iter()
            .map(|(path, source)| extract_file(path, source))
            .collect();
        let mut resolver = Resolver::new();
        resolver.index_extractions(&extractions);
        let resolved = resolver.resolve_all(&extractions).unwrap();

        let edge = resolved
            .edges
            .iter()
            .find(|e| {
                e.edge_kind == EdgeKind::Imports && e.source_file == *src && e.target_file == *dst
            })
            .unwrap_or_else(|| panic!("{lang}: expected exact Imports edge {src} -> {dst}"));
        assert_eq!(
            edge.evidence.expect("resolved edge carries evidence").kind,
            ResolutionKind::ImportScoped,
            "{lang}: exact import match must emit ImportScoped"
        );
        assert_eq!(
            edge.confidence,
            Confidence::DETERMINISTIC,
            "{lang}: exact import match must score at DETERMINISTIC"
        );
    }
}

#[test]
fn c_family_and_erlang_basename_fallback_emits_unique_global_high_and_not_deterministic_bindings() {
    use devmap_extract::model::Confidence;
    use devmap_resolve::model::ResolutionKind;

    let cases: &[ImportConfidenceCase<'_>] = &[
        (
            "c",
            &[
                (
                    "app/main.c",
                    "#include \"util.h\"\nint main(void){return 0;}\n",
                ),
                ("third_party/custom_inc/util.h", "int helper(void);\n"),
            ],
            "app/main.c",
            "third_party/custom_inc/util.h",
        ),
        (
            "cpp",
            &[
                (
                    "app/main.cpp",
                    "#include \"widget.hpp\"\nvoid run(Widget* w) { w->draw(); }\n",
                ),
                (
                    "vendor/unconfigured/widget.hpp",
                    "class Widget { public: void draw(); };\n",
                ),
            ],
            "app/main.cpp",
            "vendor/unconfigured/widget.hpp",
        ),
        (
            "erlang",
            &[
                (
                    "src/app.erl",
                    "-module(app).\n-include_lib(\"mydep/include/records.hrl\").\nrun() -> ok.\n",
                ),
                ("deps/mydep/priv_headers/records.hrl", "-record(r, {a}).\n"),
            ],
            "src/app.erl",
            "deps/mydep/priv_headers/records.hrl",
        ),
    ];

    for (lang, files, src, dst) in cases {
        let extractions: Vec<Extraction> = files
            .iter()
            .map(|(path, source)| extract_file(path, source))
            .collect();
        let mut resolver = Resolver::new();
        resolver.index_extractions(&extractions);
        let resolved = resolver.resolve_all(&extractions).unwrap();

        let edge = resolved
            .edges
            .iter()
            .find(|e| {
                e.edge_kind == EdgeKind::Imports && e.source_file == *src && e.target_file == *dst
            })
            .unwrap_or_else(|| {
                panic!("{lang}: expected basename-fallback Imports edge {src} -> {dst}")
            });
        assert_eq!(
            edge.evidence.expect("resolved edge carries evidence").kind,
            ResolutionKind::UniqueGlobal,
            "{lang}: basename-fallback import must emit UniqueGlobal"
        );
        assert_eq!(
            edge.confidence,
            Confidence::HIGH,
            "{lang}: basename-fallback import must score at HIGH, below DETERMINISTIC"
        );

        // Downstream calls in the C++ case must not be elevated to DETERMINISTIC
        // through deterministic file_bindings / cstyle_included_files.
        for call_edge in resolved
            .edges
            .iter()
            .filter(|e| e.edge_kind == EdgeKind::Calls && e.source_file == *src)
        {
            assert!(
                call_edge.confidence < Confidence::DETERMINISTIC,
                "{lang}: basename-fallback include must not elevate downstream call to DETERMINISTIC, got {call_edge:?}"
            );
        }
    }
}

fn unresolved_imports(files: &[(&str, &str)]) -> Vec<(String, String)> {
    use devmap_resolve::model::UnresolvedKind;
    let extractions: Vec<Extraction> = files
        .iter()
        .map(|(path, source)| extract_file(path, source))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolved = resolver.resolve_all(&extractions).unwrap();
    let mut rows: Vec<(String, String)> = resolved
        .unresolved
        .iter()
        .filter(|u| u.kind == UnresolvedKind::Import)
        .map(|u| (u.source_file.clone(), u.callee_name.clone()))
        .collect();
    rows.sort();
    rows
}

// ---------------------------------------------------------------------------
// C# semantic `using` resolution (non-folder-aligned namespaces, static types,
// aliases, global usings, and external namespace abstention).
// ---------------------------------------------------------------------------

#[test]
fn csharp_using_namespace_static_alias_and_global_resolve_non_folder_aligned_files() {
    assert_imports(
        &[
            (
                "src/entry/App.cs",
                "using System;\n\
                 using MyApp.Services;\n\
                 using static MyApp.Math.MathUtil;\n\
                 using OrderSvc = MyApp.Domain.OrderService;\n\
                 using DomainAlias = MyApp.Extra;\n\
                 namespace MyApp.Entry;\n\
                 public class App {}\n",
            ),
            (
                "src/entry/GlobalUsings.cs",
                "global using MyApp.Services;\n\
                 global using static MyApp.Math.MathUtil;\n",
            ),
            (
                "weird/folder/One.cs",
                "namespace MyApp.Services;\npublic class BillingService {}\n",
            ),
            (
                "other/dir/Two.cs",
                "namespace MyApp.Services {\n    public class NotificationService {}\n}\n",
            ),
            (
                "anywhere/Helpers.cs",
                "namespace MyApp.Math;\npublic static class MathUtil { public static int Add(int a, int b) => a + b; }\n",
            ),
            (
                "deep/nested/Orders.cs",
                "namespace MyApp.Domain;\npublic class OrderService {}\n",
            ),
            (
                "misc/ExtraDefs.cs",
                "namespace MyApp.Extra;\npublic class ExtraThing {}\n",
            ),
        ],
        &[
            ("src/entry/App.cs", "anywhere/Helpers.cs"),
            ("src/entry/App.cs", "deep/nested/Orders.cs"),
            ("src/entry/App.cs", "misc/ExtraDefs.cs"),
            ("src/entry/App.cs", "other/dir/Two.cs"),
            ("src/entry/App.cs", "weird/folder/One.cs"),
            ("src/entry/GlobalUsings.cs", "anywhere/Helpers.cs"),
            ("src/entry/GlobalUsings.cs", "other/dir/Two.cs"),
            ("src/entry/GlobalUsings.cs", "weird/folder/One.cs"),
        ],
    );

    // External `using System;` must not emit UnresolvedKind::Import.
    assert!(
        unresolved_imports(&[(
            "src/App.cs",
            "using System;\nusing System.Collections.Generic;\nclass App {}\n",
        )])
        .is_empty(),
        "external C# namespaces must not record UnresolvedKind::Import"
    );
}

#[test]
fn csharp_using_own_namespace_excludes_self_edge() {
    assert_imports(
        &[
            (
                "a/One.cs",
                "using MyApp.Shared;\nnamespace MyApp.Shared;\npublic class One {}\n",
            ),
            ("b/Two.cs", "namespace MyApp.Shared;\npublic class Two {}\n"),
        ],
        &[("a/One.cs", "b/Two.cs")],
    );
}

// ---------------------------------------------------------------------------
// Protobuf path-based import resolution and external abstention.
// ---------------------------------------------------------------------------

#[test]
fn protobuf_relative_and_root_based_imports_resolve_without_false_unresolved() {
    let files = [
        (
            "proto/api/v1/service.proto",
            "syntax = \"proto3\";\n\
             import \"./common.proto\";\n\
             import \"../../shared/types.proto\";\n\
             import \"api/v1/user.proto\";\n\
             import \"google/protobuf/timestamp.proto\";\n\
             message ServiceReq {}\n",
        ),
        (
            "proto/api/v1/common.proto",
            "syntax = \"proto3\";\nmessage Common {}\n",
        ),
        (
            "proto/shared/types.proto",
            "syntax = \"proto3\";\nmessage SharedType {}\n",
        ),
        (
            "proto/api/v1/user.proto",
            "syntax = \"proto3\";\nmessage User {}\n",
        ),
        // Same basename as google/protobuf/timestamp.proto — must NOT be matched
        // because protobuf is excluded from the unique-basename stem rung.
        (
            "unrelated/timestamp.proto",
            "syntax = \"proto3\";\nmessage LocalTimestamp {}\n",
        ),
    ];

    assert_imports(
        &files,
        &[
            ("proto/api/v1/service.proto", "proto/api/v1/common.proto"),
            ("proto/api/v1/service.proto", "proto/api/v1/user.proto"),
            ("proto/api/v1/service.proto", "proto/shared/types.proto"),
        ],
    );
    assert!(
        unresolved_imports(&files).is_empty(),
        "indexed relative proto imports and external google/protobuf imports must emit zero UnresolvedKind::Import"
    );
}

#[test]
fn protobuf_missing_relative_import_never_falls_back_to_root() {
    let files = [
        (
            "proto/sub/service.proto",
            "syntax = \"proto3\";\nimport \"./missing.proto\";\nmessage Req {}\n",
        ),
        (
            "missing.proto",
            "syntax = \"proto3\";\nmessage RootMissing {}\n",
        ),
    ];
    assert_imports(&files, &[]);
    assert_eq!(
        unresolved_imports(&files),
        vec![(
            "proto/sub/service.proto".to_string(),
            "./missing.proto".to_string()
        )]
    );
}

// ---------------------------------------------------------------------------
// PowerShell dot-source and Import-Module resolution.
// ---------------------------------------------------------------------------

#[test]
fn powershell_dot_sources_and_import_module_resolve_across_separators_and_manifests() {
    let files = [
        (
            "scripts/deploy/run.ps1",
            ". ./helper.ps1\n\
             . .\\lib\\util.ps1\n\
             . common.ps1\n\
             Import-Module MyMod\n\
             Import-Module ManifestMod\n\
             Import-Module ./LocalMod\n\
             Import-Module Microsoft.PowerShell.Utility\n\
             function Invoke-Deploy { }\n",
        ),
        ("scripts/deploy/helper.ps1", "function Get-Helper { 1 }\n"),
        ("scripts/deploy/lib/util.ps1", "function Get-Util { 2 }\n"),
        ("scripts/common.ps1", "function Get-Common { 3 }\n"),
        (
            "modules/MyMod/MyMod.psm1",
            "function Invoke-MyMod { 4 }\nExport-ModuleMember -Function Invoke-MyMod\n",
        ),
        (
            "Modules/ManifestMod/ManifestMod.psd1",
            "@{ ModuleVersion = '1.0.0' }\n",
        ),
        (
            "scripts/deploy/LocalMod/LocalMod.psm1",
            "function Invoke-LocalMod { 5 }\n",
        ),
    ];

    assert_imports(
        &files,
        &[
            (
                "scripts/deploy/run.ps1",
                "Modules/ManifestMod/ManifestMod.psd1",
            ),
            ("scripts/deploy/run.ps1", "modules/MyMod/MyMod.psm1"),
            ("scripts/deploy/run.ps1", "scripts/common.ps1"),
            (
                "scripts/deploy/run.ps1",
                "scripts/deploy/LocalMod/LocalMod.psm1",
            ),
            ("scripts/deploy/run.ps1", "scripts/deploy/helper.ps1"),
            ("scripts/deploy/run.ps1", "scripts/deploy/lib/util.ps1"),
        ],
    );
    assert!(
        unresolved_imports(&files).is_empty(),
        "indexed PowerShell relative dot-sources and built-in modules must emit zero UnresolvedKind::Import"
    );
}

#[test]
fn powershell_missing_relative_dot_source_never_falls_back_to_root() {
    let files = [
        (
            "scripts/sub/run.ps1",
            ". ./missing.ps1\n. .\\also_missing.ps1\n",
        ),
        ("missing.ps1", "function RootMissing { }\n"),
        ("also_missing.ps1", "function RootAlsoMissing { }\n"),
    ];
    assert_imports(&files, &[]);
    assert_eq!(
        unresolved_imports(&files),
        vec![
            (
                "scripts/sub/run.ps1".to_string(),
                "./missing.ps1".to_string()
            ),
            (
                "scripts/sub/run.ps1".to_string(),
                ".\\also_missing.ps1".to_string()
            ),
        ]
    );
}

// ---------------------------------------------------------------------------
// Extractor-resolver parity guard: every language in IMPORT_EXTRACTION_LANGUAGES
// must have resolver coverage and emit an EdgeKind::Imports edge on a minimal
// two-file fixture.
// ---------------------------------------------------------------------------

#[test]
fn every_import_extraction_language_has_resolver_coverage() {
    use devmap_extract::langimports::IMPORT_EXTRACTION_LANGUAGES;

    let fixture_for = |lang: &str| -> Option<[(&'static str, &'static str); 2]> {
        Some(match lang {
            "c" => [
                (
                    "src/main.c",
                    "#include \"util.h\"\nint main(void){return 0;}\n",
                ),
                ("src/util.h", "int helper(void);\n"),
            ],
            "cfml" => [
                ("index.cfm", "<cfinclude template=\"header.cfm\">\n"),
                ("header.cfm", "<cfoutput>hi</cfoutput>\n"),
            ],
            "cpp" => [
                (
                    "src/main.cpp",
                    "#include \"util.hpp\"\nint main(){return 0;}\n",
                ),
                ("src/util.hpp", "int helper();\n"),
            ],
            "csharp" => [
                (
                    "app/Program.cs",
                    "using MyApp.Services;\nclass Program {}\n",
                ),
                (
                    "lib/Svc.cs",
                    "namespace MyApp.Services;\npublic class Svc {}\n",
                ),
            ],
            "cuda" => [
                (
                    "src/kernel.cu",
                    "#include \"math.cuh\"\n__global__ void k() {}\n",
                ),
                ("src/math.cuh", "__device__ int add(int a, int b);\n"),
            ],
            "dart" => [
                (
                    "lib/app.dart",
                    "import 'package:app/helper.dart';\nvoid main() {}\n",
                ),
                ("lib/helper.dart", "int help() => 1;\n"),
            ],
            "erlang" => [
                (
                    "src/app.erl",
                    "-module(app).\n-include(\"records.hrl\").\nrun() -> ok.\n",
                ),
                ("include/records.hrl", "-record(r, {a}).\n"),
            ],
            "hcl" => [
                (
                    "main.tf",
                    "module \"vpc\" {\n  source = \"./modules/vpc\"\n}\n",
                ),
                ("modules/vpc/main.tf", "output \"id\" {\n  value = 1\n}\n"),
            ],
            "java" => [
                (
                    "src/main/java/app/App.java",
                    "package app;\nimport com.foo.Bar;\nclass App {}\n",
                ),
                (
                    "src/main/java/com/foo/Bar.java",
                    "package com.foo;\npublic class Bar {}\n",
                ),
            ],
            "kotlin" => [
                (
                    "src/main/kotlin/app/App.kt",
                    "package app\nimport com.foo.Bar\nfun main() {}\n",
                ),
                (
                    "src/main/kotlin/com/foo/Bar.kt",
                    "package com.foo\nclass Bar\n",
                ),
            ],
            "lua" => [
                ("src/main.lua", "local u = require(\"app.util\")\n"),
                (
                    "src/app/util.lua",
                    "return { f = function() return 1 end }\n",
                ),
            ],
            "luau" => [
                ("src/main.luau", "local u = require(\"app.util\")\n"),
                (
                    "src/app/util.luau",
                    "return { f = function() return 1 end }\n",
                ),
            ],
            "nix" => [
                ("default.nix", "let lib = import ./lib; in lib\n"),
                ("lib/default.nix", "{ x = 1; }\n"),
            ],
            "objc" => [
                (
                    "src/main.m",
                    "#import \"Helper.h\"\nint main(void) { return 0; }\n",
                ),
                ("src/Helper.h", "void help(void);\n"),
            ],
            "pascal" => [
                (
                    "src/App.pas",
                    "unit App;\ninterface\nuses App.Helpers;\nimplementation\nend.\n",
                ),
                (
                    "src/App.Helpers.pas",
                    "unit App.Helpers;\ninterface\nimplementation\nend.\n",
                ),
            ],
            "php" => [
                ("src/App.php", "<?php\nrequire_once 'lib/util.php';\n"),
                ("lib/util.php", "<?php\nfunction util() { return 1; }\n"),
            ],
            "powershell" => [
                ("scripts/main.ps1", ". ./helper.ps1\n"),
                ("scripts/helper.ps1", "function Get-Help { 1 }\n"),
            ],
            "protobuf" => [
                (
                    "proto/service.proto",
                    "syntax = \"proto3\";\nimport \"./common.proto\";\nmessage Req {}\n",
                ),
                (
                    "proto/common.proto",
                    "syntax = \"proto3\";\nmessage Common {}\n",
                ),
            ],
            "r" => [
                ("R/main.R", "source(\"helpers.R\")\n"),
                ("R/helpers.R", "help_fn <- function(x) x\n"),
            ],
            "ruby" => [
                ("app/main.rb", "require_relative 'helper'\n"),
                ("app/helper.rb", "def help; 2; end\n"),
            ],
            "rust" => [
                ("src/lib.rs", "pub mod parser;\n"),
                ("src/parser.rs", "pub fn parse() {}\n"),
            ],
            "scala" => [
                (
                    "src/main/scala/app/App.scala",
                    "package app\nimport foo.bar.Baz\nobject App\n",
                ),
                (
                    "src/main/scala/foo/bar/Baz.scala",
                    "package foo.bar\nclass Baz\n",
                ),
            ],
            "shell" => [
                (
                    "scripts/run.sh",
                    "#!/usr/bin/env bash\nsource ./helper.sh\n",
                ),
                ("scripts/helper.sh", "helper() { echo ok; }\n"),
            ],
            "solidity" => [
                (
                    "contracts/Token.sol",
                    "pragma solidity ^0.8.0;\nimport \"./Ownable.sol\";\ncontract Token {}\n",
                ),
                (
                    "contracts/Ownable.sol",
                    "pragma solidity ^0.8.0;\ncontract Ownable {}\n",
                ),
            ],
            "swift" => [
                ("Sources/App/main.swift", "import Kit\nfunc start() {}\n"),
                ("Sources/Kit/Kit.swift", "public func run() {}\n"),
            ],
            _ => return None,
        })
    };

    for &lang in IMPORT_EXTRACTION_LANGUAGES {
        let fixture = fixture_for(lang).unwrap_or_else(|| {
            panic!(
                "language {lang:?} is in IMPORT_EXTRACTION_LANGUAGES but has no resolver parity fixture"
            )
        });
        let edges = import_edges(&fixture);
        assert!(
            edges.iter().any(|(src, _)| src == fixture[0].0),
            "language {lang:?} in IMPORT_EXTRACTION_LANGUAGES emitted no EdgeKind::Imports edge from {}: got {edges:?}",
            fixture[0].0
        );
    }
}
