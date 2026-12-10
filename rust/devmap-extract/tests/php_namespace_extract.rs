//! PHP namespace scope, grouped `use`, `__DIR__`/`dirname(__FILE__)` require,
//! typed parameter / constructor property promotion, and `composer.json` PSR-4
//! extraction tests.

use devmap_extract::extract_file;
use devmap_extract::gomod::parse_composer_psr4;
use devmap_extract::model::{PhpUseKind, ReferenceKind, SymbolKind};

#[test]
fn statement_and_bracketed_namespaces_stamp_symbol_php_namespace() {
    let stmt_src = r#"<?php
namespace Acme\Core;

class Engine {
    public function run(): void {}
}

function boot(): void {}
"#;
    let ext = extract_file("legacy/engine_v2.php", stmt_src);
    assert_eq!(ext.php_namespace_scopes.len(), 1);
    assert_eq!(ext.php_namespace_scopes[0].path, "Acme\\Core");

    let engine = ext
        .symbols
        .iter()
        .find(|s| s.name == "Engine" && s.kind == SymbolKind::Class)
        .expect("Engine class extracted");
    assert_eq!(engine.php_namespace.as_deref(), Some("Acme\\Core"));

    let run = ext
        .symbols
        .iter()
        .find(|s| s.name == "run")
        .expect("run method extracted");
    assert_eq!(run.php_namespace.as_deref(), Some("Acme\\Core"));

    let boot = ext
        .symbols
        .iter()
        .find(|s| s.name == "boot")
        .expect("boot function extracted");
    assert_eq!(boot.php_namespace.as_deref(), Some("Acme\\Core"));

    let bracketed_src = r#"<?php
namespace Alpha\Sub {
    class One {}
}
namespace Beta {
    class Two {}
}
namespace {
    class GlobalCls {}
}
"#;
    let bext = extract_file("multi.php", bracketed_src);
    assert_eq!(bext.php_namespace_scopes.len(), 3);

    let one = bext
        .symbols
        .iter()
        .find(|s| s.name == "One")
        .expect("One extracted");
    assert_eq!(one.php_namespace.as_deref(), Some("Alpha\\Sub"));

    let two = bext
        .symbols
        .iter()
        .find(|s| s.name == "Two")
        .expect("Two extracted");
    assert_eq!(two.php_namespace.as_deref(), Some("Beta"));

    let global_cls = bext
        .symbols
        .iter()
        .find(|s| s.name == "GlobalCls")
        .expect("GlobalCls extracted");
    assert_eq!(global_cls.php_namespace, None);
}

#[test]
fn grouped_use_prefix_joining_and_aliases_are_extracted() {
    let src = r#"<?php
namespace App;

use A\B\{C, D as AliasD, Sub\E as AliasE};
use function Acme\Core\helper as run_helper;
use const Acme\Core\VERSION;
"#;
    let ext = extract_file("app.php", src);

    let specs: Vec<(&str, Option<&str>)> = ext
        .imports
        .iter()
        .map(|i| (i.module_specifier.as_str(), i.alias.as_deref()))
        .collect();
    assert_eq!(
        specs,
        vec![
            ("A\\B\\C", None),
            ("A\\B\\D", Some("AliasD")),
            ("A\\B\\Sub\\E", Some("AliasE")),
            ("Acme\\Core\\helper", Some("run_helper")),
            ("Acme\\Core\\VERSION", None),
        ]
    );

    let uses: Vec<(PhpUseKind, &str, &str)> = ext
        .php_uses
        .iter()
        .map(|u| (u.kind, u.target.as_str(), u.alias.as_str()))
        .collect();
    assert_eq!(
        uses,
        vec![
            (PhpUseKind::Class, "A\\B\\C", "C"),
            (PhpUseKind::Class, "A\\B\\D", "AliasD"),
            (PhpUseKind::Class, "A\\B\\Sub\\E", "AliasE"),
            (PhpUseKind::Function, "Acme\\Core\\helper", "run_helper"),
            (PhpUseKind::Const, "Acme\\Core\\VERSION", "VERSION"),
        ]
    );
}

#[test]
fn dir_and_dirname_file_requires_normalize_to_relative_specifiers() {
    let src = r#"<?php
require __DIR__ . '/util.php';
require_once dirname(__FILE__) . '/sub/helper.php';
include dirname(__DIR__) . '/shared.php';
"#;
    let ext = extract_file("src/entry.php", src);
    let specs: Vec<&str> = ext
        .imports
        .iter()
        .map(|i| i.module_specifier.as_str())
        .collect();
    assert_eq!(
        specs,
        vec!["./util.php", "./sub/helper.php", "../shared.php"]
    );
}

#[test]
fn simple_parameter_and_promoted_constructor_property_emit_type_refs() {
    let src = r#"<?php
namespace App;

class Checkout {
    public function __construct(
        private BillingClient $client,
        \Shipping\Client $shipper,
    ) {}

    public function handle(Sub\Order $order): void {}
}
"#;
    let ext = extract_file("src/Checkout.php", src);

    let type_refs: Vec<(&str, Option<&str>, Option<&str>)> = ext
        .references
        .iter()
        .filter(|r| r.kind == ReferenceKind::Type)
        .map(|r| {
            (
                r.name.as_str(),
                r.assigned_to.as_deref(),
                r.enclosing_symbol.as_deref(),
            )
        })
        .collect();

    assert!(
        type_refs
            .iter()
            .any(|(ty, var, scope)| *ty == "BillingClient"
                && *var == Some("$client")
                && scope
                    .is_some_and(|s| s.ends_with(". __construct") || s.ends_with(".__construct"))),
        "promoted param should emit callable-scoped Type ref, got {type_refs:?}"
    );
    assert!(
        type_refs
            .iter()
            .any(|(ty, var, scope)| *ty == "BillingClient"
                && *var == Some("$client")
                && scope.is_some_and(|s| s.ends_with("::Checkout"))),
        "promoted param should also emit class-scoped Type ref, got {type_refs:?}"
    );
    assert!(
        type_refs
            .iter()
            .any(|(ty, var, _)| *ty == "\\Shipping\\Client" && *var == Some("$shipper")),
        "qualified_name parameter type should preserve leading backslash, got {type_refs:?}"
    );
    assert!(
        type_refs
            .iter()
            .any(|(ty, var, _)| *ty == "Sub\\Order" && *var == Some("$order")),
        "relative qualified_name parameter type should be extracted, got {type_refs:?}"
    );
}

#[test]
fn composer_json_psr4_parses_single_and_array_mappings() {
    let json = r#"{
        "autoload": {
            "psr-4": {
                "Acme\\Core\\": "legacy/core/",
                "Acme\\Multi\\": ["src/a/", "src/b"]
            }
        },
        "autoload-dev": {
            "psr-4": {
                "Acme\\Tests\\": "tests/"
            }
        }
    }"#;
    let parsed = parse_composer_psr4("", json)
        .expect("valid json")
        .expect("has psr-4 mappings");
    assert_eq!(parsed.dir, "");
    assert_eq!(
        parsed.mappings,
        vec![
            (
                "Acme\\Multi".to_string(),
                vec!["src/a".to_string(), "src/b".to_string()]
            ),
            ("Acme\\Tests".to_string(), vec!["tests".to_string()]),
            ("Acme\\Core".to_string(), vec!["legacy/core".to_string()]),
        ]
    );
}
