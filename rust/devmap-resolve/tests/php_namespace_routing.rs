//! Corpus-wide PHP namespace index + Composer PSR-4 fallback resolution tests.

use devmap_extract::extract_file;
use devmap_extract::gomod::{parse_composer_psr4, ProjectManifests};
use devmap_extract::model::EdgeKind;
use devmap_resolve::Resolver;

fn resolve_php(
    files: &[(&str, &str)],
    composer_jsons: &[(&str, &str)],
) -> devmap_resolve::ResolutionResult {
    let extractions: Vec<_> = files
        .iter()
        .map(|(path, src)| extract_file(path, src))
        .collect();
    let mut manifests = ProjectManifests::default();
    for (path, json) in composer_jsons {
        if let Ok(Some(psr4)) = parse_composer_psr4(path, json) {
            manifests.composer_psr4.push(psr4);
        }
    }
    let mut resolver = Resolver::new();
    resolver.index_project_manifests(&manifests);
    resolver.index_extractions(&extractions);
    resolver.resolve_all(&extractions).expect("resolve_all")
}

fn import_targets(res: &devmap_resolve::ResolutionResult, source_file: &str) -> Vec<String> {
    let mut targets: Vec<String> = res
        .edges
        .iter()
        .filter(|e| e.edge_kind == EdgeKind::Imports && e.source_file == source_file)
        .map(|e| e.target_file.clone())
        .collect();
    targets.sort();
    targets
}

fn call_targets(
    res: &devmap_resolve::ResolutionResult,
    source_file: &str,
    callee_suffix: &str,
) -> Vec<(String, String)> {
    res.edges
        .iter()
        .filter(|e| {
            e.edge_kind == EdgeKind::Calls
                && e.source_file == source_file
                && e.target_symbol.ends_with(callee_suffix)
        })
        .map(|e| (e.target_file.clone(), e.target_symbol.clone()))
        .collect()
}

#[test]
fn non_psr4_php_file_is_resolved_by_namespace_index() {
    let res = resolve_php(
        &[
            (
                "legacy/engine_v2.php",
                "<?php\nnamespace Acme\\Core;\nclass Engine {\n    public function run(): void {}\n}\n",
            ),
            (
                "app/boot.php",
                "<?php\nnamespace App;\nuse Acme\\Core\\Engine;\nfunction start(Engine $e): void { $e->run(); }\n",
            ),
        ],
        &[],
    );

    assert_eq!(
        import_targets(&res, "app/boot.php"),
        vec!["legacy/engine_v2.php".to_string()]
    );
    let calls = call_targets(&res, "app/boot.php", ".run");
    assert_eq!(
        calls,
        vec![(
            "legacy/engine_v2.php".to_string(),
            "legacy/engine_v2.php::Engine.run".to_string()
        )]
    );
}

#[test]
fn grouped_use_and_dir_require_produce_accurate_file_edges() {
    let res = resolve_php(
        &[
            ("lib/c_impl.php", "<?php\nnamespace A\\B;\nclass C {}\n"),
            ("lib/d_impl.php", "<?php\nnamespace A\\B;\nclass D {}\n"),
            ("app/util.php", "<?php\nfunction helper(): void {}\n"),
            ("app/extra.php", "<?php\nfunction extra(): void {}\n"),
            (
                "app/entry.php",
                r#"<?php
namespace App;
use A\B\{C, D as AliasD};
require __DIR__ . '/util.php';
require_once dirname(__FILE__) . '/extra.php';
"#,
            ),
        ],
        &[],
    );

    assert_eq!(
        import_targets(&res, "app/entry.php"),
        vec![
            "app/extra.php".to_string(),
            "app/util.php".to_string(),
            "lib/c_impl.php".to_string(),
            "lib/d_impl.php".to_string(),
        ]
    );
}

#[test]
fn composer_psr4_fallback_resolves_when_namespace_index_has_no_match() {
    let composer = r#"{
        "autoload": {
            "psr-4": {
                "Acme\\Custom\\": "custom_root/"
            }
        }
    }"#;
    // File exists at the Composer PSR-4 path, but does not declare a matching
    // class symbol (e.g. procedural / marker file), so PhpNamespaceIndex misses
    // and Composer PSR-4 fallback resolves it.
    let res = resolve_php(
        &[
            ("custom_root/Services/Mailer.php", "<?php\n// marker\n"),
            (
                "app/send.php",
                "<?php\nuse Acme\\Custom\\Services\\Mailer;\n",
            ),
        ],
        &[("", composer)],
    );

    assert_eq!(
        import_targets(&res, "app/send.php"),
        vec!["custom_root/Services/Mailer.php".to_string()]
    );
}

#[test]
fn duplicate_fqn_declarations_abstain_instead_of_picking_by_order() {
    let res = resolve_php(
        &[
            (
                "legacy/engine_a.php",
                "<?php\nnamespace Acme\\Core;\nclass Engine {\n    public function run(): void {}\n}\n",
            ),
            (
                "legacy/engine_b.php",
                "<?php\nnamespace Acme\\Core;\nclass Engine {\n    public function run(): void {}\n}\n",
            ),
            (
                "app/boot.php",
                "<?php\nnamespace App;\nuse Acme\\Core\\Engine;\nfunction start(Engine $e): void { $e->run(); }\n",
            ),
        ],
        &[],
    );

    // Import edge must abstain when two files declare the same FQN.
    assert!(
        import_targets(&res, "app/boot.php").is_empty(),
        "duplicate FQN must not produce an import edge, got {:?}",
        import_targets(&res, "app/boot.php")
    );
    // Call edge to `run` must also abstain into unresolved.
    assert!(
        call_targets(&res, "app/boot.php", ".run").is_empty(),
        "duplicate FQN method call must abstain, got {:?}",
        call_targets(&res, "app/boot.php", ".run")
    );
    assert!(
        res.unresolved
            .iter()
            .any(|u| u.source_file == "app/boot.php" && u.callee_name == "run"),
        "abstained duplicate FQN call should be recorded in unresolved ledger"
    );
}

#[test]
fn constructor_property_promotion_aliases_and_qualified_types_disambiguate_methods() {
    let res = resolve_php(
        &[
            (
                "legacy/billing_client.php",
                "<?php\nnamespace Billing;\nclass Client {\n    public function charge(): void {}\n}\n",
            ),
            (
                "legacy/shipping_client.php",
                "<?php\nnamespace Shipping;\nclass Client {\n    public function charge(): void {}\n}\n",
            ),
            (
                "app/checkout.php",
                r#"<?php
namespace App;

use Billing\Client as BillingClient;

class Checkout {
    public function __construct(private BillingClient $client) {}

    public function pay(): void {
        $this->client->charge();
    }

    public function ship(\Shipping\Client $shipper): void {
        $shipper->charge();
    }
}
"#,
            ),
        ],
        &[],
    );

    let pay_calls: Vec<_> = res
        .edges
        .iter()
        .filter(|e| {
            e.edge_kind == EdgeKind::Calls
                && e.source_file == "app/checkout.php"
                && e.source_symbol.ends_with(".pay")
        })
        .map(|e| (e.target_file.as_str(), e.target_symbol.as_str()))
        .collect();
    assert_eq!(
        pay_calls,
        vec![(
            "legacy/billing_client.php",
            "legacy/billing_client.php::Client.charge"
        )]
    );

    let ship_calls: Vec<_> = res
        .edges
        .iter()
        .filter(|e| {
            e.edge_kind == EdgeKind::Calls
                && e.source_file == "app/checkout.php"
                && e.source_symbol.ends_with(".ship")
        })
        .map(|e| (e.target_file.as_str(), e.target_symbol.as_str()))
        .collect();
    assert_eq!(
        ship_calls,
        vec![(
            "legacy/shipping_client.php",
            "legacy/shipping_client.php::Client.charge"
        )]
    );
}

#[test]
fn same_namespace_relative_type_and_aliased_function_resolve_cleanly() {
    let res = resolve_php(
        &[
            (
                "pkg/sub_worker.php",
                "<?php\nnamespace Acme\\Sub;\nclass Worker {\n    public function work(): void {}\n}\n",
            ),
            (
                "pkg/other_worker.php",
                "<?php\nnamespace Other\\Sub;\nclass Worker {\n    public function work(): void {}\n}\n",
            ),
            (
                "pkg/helpers.php",
                "<?php\nnamespace Acme\\Utils;\nfunction format_id(): string { return 'x'; }\n",
            ),
            (
                "pkg/runner.php",
                r#"<?php
namespace Acme;

use function Acme\Utils\format_id as fmt_id;

function run(Sub\Worker $w): void {
    $w->work();
    fmt_id();
}
"#,
            ),
        ],
        &[],
    );

    let work_calls = call_targets(&res, "pkg/runner.php", ".work");
    assert_eq!(
        work_calls,
        vec![(
            "pkg/sub_worker.php".to_string(),
            "pkg/sub_worker.php::Worker.work".to_string()
        )]
    );

    let fn_calls = call_targets(&res, "pkg/runner.php", "::format_id");
    assert_eq!(
        fn_calls,
        vec![(
            "pkg/helpers.php".to_string(),
            "pkg/helpers.php::format_id".to_string()
        )]
    );
}

#[test]
fn namespace_index_takes_precedence_over_composer_psr4_fallback() {
    let composer = r#"{
        "autoload": {
            "psr-4": {
                "Acme\\": "src/"
            }
        }
    }"#;
    let res = resolve_php(
        &[
            ("src/Engine.php", "<?php\n// empty stub\n"),
            (
                "legacy/engine_v2.php",
                "<?php\nnamespace Acme;\nclass Engine {}\n",
            ),
            ("app/use_it.php", "<?php\nuse Acme\\Engine;\n"),
        ],
        &[("", composer)],
    );

    assert_eq!(
        import_targets(&res, "app/use_it.php"),
        vec!["legacy/engine_v2.php".to_string()]
    );
}

#[test]
fn bracketed_namespaces_in_one_file_disambiguate_same_named_classes() {
    let res = resolve_php(
        &[
            (
                "lib/clients.php",
                r#"<?php
namespace Billing {
    class Client {
        public function bill(): void {}
    }
}
namespace Shipping {
    class Client {
        public function ship(): void {}
    }
}
"#,
            ),
            (
                "app/use_billing.php",
                r#"<?php
namespace App;
use Billing\Client;
function run(Client $c): void {
    $c->bill();
}
"#,
            ),
        ],
        &[],
    );

    assert_eq!(
        import_targets(&res, "app/use_billing.php"),
        vec!["lib/clients.php".to_string()]
    );
    let calls = call_targets(&res, "app/use_billing.php", ".bill");
    assert_eq!(
        calls,
        vec![(
            "lib/clients.php".to_string(),
            "lib/clients.php::Client.bill".to_string()
        )]
    );
}
