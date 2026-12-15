//! PowerShell is parsed by `tree-sitter-powershell` and extracts functions and calls.

use devmap_extract::extract_file;
use devmap_extract::model::{ParseOutcome, SymbolKind};

#[test]
fn a_powershell_script_is_parsed_and_extracts_functions_and_calls() {
    let source = "function Get-Widget {\n    param($Name)\n    Write-Output $Name\n}\n\n\
                  function Install-Thing { Get-Widget -Name x }\n";
    let extraction = extract_file("scripts/install.ps1", source);
    assert_eq!(extraction.language, "powershell");
    assert!(
        matches!(extraction.parse_outcome, ParseOutcome::Clean),
        "PowerShell now links tree-sitter-powershell and should parse Clean: {:?}",
        extraction.parse_outcome
    );
    let functions: Vec<&str> = extraction
        .symbols
        .iter()
        .filter(|symbol| symbol.kind != SymbolKind::File)
        .map(|symbol| symbol.name.as_str())
        .collect();
    for name in ["Get-Widget", "Install-Thing"] {
        assert!(
            functions.contains(&name),
            "{name} not extracted: {functions:?}"
        );
    }
    assert!(
        extraction.calls.iter().any(|call| {
            call.caller_symbol.as_deref() == Some("scripts/install.ps1::Install-Thing")
                && call.callee_name == "Get-Widget"
        }),
        "expected Install-Thing -> Get-Widget call, got {:?}",
        extraction.calls
    );
}
