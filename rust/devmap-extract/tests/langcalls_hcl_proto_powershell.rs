//! Targeted call, declaration, and import extraction tests for Terraform (`hcl`),
//! Protocol Buffers (`protobuf`), and PowerShell (`powershell`).

use devmap_extract::extract_file;
use devmap_extract::model::{ParseOutcome, ReferenceKind, SymbolKind};

#[test]
fn hcl_extracts_function_and_static_module_calls_and_preserves_directory_imports() {
    let source = r#"
module "vpc" {
  source = "./modules/vpc"
}

module "dynamic_mod" {
  source = "${path.module}/dynamic"
}

module "directive_mod" {
  source = "%{if true}./a%{else}./b%{endif}"
}

resource "aws_s3_bucket" "logs" {
  bucket = lower(format("logs-%s", var.env))
}
"#;
    let ext = extract_file("infra/main.tf", source);
    assert_eq!(ext.language, "hcl");
    assert_eq!(ext.parse_outcome, ParseOutcome::Clean);

    let callees: Vec<&str> = ext.calls.iter().map(|c| c.callee_name.as_str()).collect();
    assert!(
        callees.contains(&"vpc"),
        "expected static module call `vpc`, got {callees:?}"
    );
    assert!(
        callees.contains(&"lower") && callees.contains(&"format"),
        "expected HCL function calls `lower` and `format`, got {callees:?}"
    );
    assert!(
        !callees
            .iter()
            .any(|c| c.contains("dynamic") || c.contains("endif") || c.contains("path.module")),
        "interpolated module source must not emit synthetic call edges: {callees:?}"
    );

    // Enclosing block attribution for function calls inside a resource block.
    let lower_call = ext
        .calls
        .iter()
        .find(|c| c.callee_name == "lower")
        .expect("lower call");
    assert_eq!(
        lower_call.caller_symbol.as_deref(),
        Some("infra/main.tf::resource.aws_s3_bucket.logs")
    );

    // Directory imports from langimports/hcl.rs remain intact.
    let import_specs: Vec<&str> = ext
        .imports
        .iter()
        .map(|i| i.module_specifier.as_str())
        .collect();
    assert!(
        import_specs.contains(&"./modules/vpc"),
        "langimports/hcl.rs must still emit directory imports: {import_specs:?}"
    );
}

#[test]
fn protobuf_extracts_rpc_calls_qualified_types_and_imports() {
    let source = r#"
syntax = "proto3";
package acme.v1;

import "common.proto";

message DrawRequest {
  string id = 1;
}

service Canvas {
  rpc Draw(DrawRequest) returns (.acme.common.DrawResponse);
}
"#;
    let ext = extract_file("proto/canvas.proto", source);
    assert_eq!(ext.language, "protobuf");
    assert_eq!(ext.parse_outcome, ParseOutcome::Clean);

    let import_specs: Vec<&str> = ext
        .imports
        .iter()
        .map(|i| i.module_specifier.as_str())
        .collect();
    assert_eq!(import_specs, vec!["common.proto"]);

    let req_call = ext
        .calls
        .iter()
        .find(|c| c.callee_name == "DrawRequest")
        .expect("DrawRequest rpc call");
    assert_eq!(req_call.receiver_expr, None);
    assert_eq!(
        req_call.caller_symbol.as_deref(),
        Some("proto/canvas.proto::Canvas.Draw")
    );

    let resp_call = ext
        .calls
        .iter()
        .find(|c| c.callee_name == "DrawResponse")
        .expect("DrawResponse rpc call");
    assert_eq!(resp_call.receiver_expr.as_deref(), Some("acme.common"));

    let call_refs: Vec<&str> = ext
        .references
        .iter()
        .filter(|r| r.kind == ReferenceKind::Call)
        .map(|r| r.name.as_str())
        .collect();
    assert!(
        call_refs.contains(&"DrawRequest") && call_refs.contains(&"DrawResponse"),
        "expected Call references for RPC types, got {call_refs:?}"
    );
}

#[test]
fn protobuf_without_rpc_emits_messages_cleanly_with_no_calls() {
    let source = r#"
syntax = "proto3";
package acme.v1;

enum Status {
  STATUS_UNSPECIFIED = 0;
  STATUS_OK = 1;
}

message Widget {
  string id = 1;
  Status status = 2;
}
"#;
    let ext = extract_file("proto/widget.proto", source);
    assert_eq!(ext.language, "protobuf");
    assert_eq!(ext.parse_outcome, ParseOutcome::Clean);
    assert!(
        ext.calls.is_empty(),
        "proto without rpc must emit 0 calls, got {:?}",
        ext.calls
    );
    let decl_names: Vec<(&str, SymbolKind)> = ext
        .symbols
        .iter()
        .filter(|s| s.kind != SymbolKind::File)
        .map(|s| (s.name.as_str(), s.kind))
        .collect();
    assert!(
        decl_names.contains(&("Widget", SymbolKind::Struct))
            && decl_names.contains(&("Status", SymbolKind::Enum)),
        "expected Widget and Status declarations, got {decl_names:?}"
    );
}

#[test]
fn powershell_extracts_static_calls_and_skips_dynamic_expansions() {
    let source = r#"
. ./helper.ps1
Import-Module MyUtils

function Get-Widget {
    return 1
}

function Invoke-Work {
    param($client, $cmd)
    Get-Widget
    $client.Run()
    & $cmd
    & "$cmd"
    & (Get-Command Get-Widget)
    & ./local-script.ps1
}
"#;
    let ext = extract_file("scripts/work.ps1", source);
    assert_eq!(ext.language, "powershell");
    assert_eq!(ext.parse_outcome, ParseOutcome::Clean);

    let callees: Vec<&str> = ext.calls.iter().map(|c| c.callee_name.as_str()).collect();
    assert!(
        callees.contains(&"Get-Widget"),
        "expected Verb-Noun call Get-Widget, got {callees:?}"
    );
    assert!(
        callees.contains(&"Run"),
        "expected method call Run, got {callees:?}"
    );
    assert!(
        !callees
            .iter()
            .any(|c| c.contains('$') || c.contains("local-script") || *c == "cmd"),
        "dynamic expansions and script paths must not emit synthetic calls: {callees:?}"
    );

    let run_call = ext
        .calls
        .iter()
        .find(|c| c.callee_name == "Run")
        .expect("Run method call");
    assert_eq!(run_call.receiver_expr.as_deref(), Some("$client"));
    assert_eq!(
        run_call.caller_symbol.as_deref(),
        Some("scripts/work.ps1::Invoke-Work")
    );

    let import_specs: Vec<&str> = ext
        .imports
        .iter()
        .map(|i| i.module_specifier.as_str())
        .collect();
    assert!(
        import_specs.contains(&"./helper.ps1") && import_specs.contains(&"MyUtils"),
        "expected static dot-source and Import-Module imports, got {import_specs:?}"
    );
}
