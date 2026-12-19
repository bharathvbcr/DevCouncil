//! Characterization: a pattern-recovered file in an unrelated language must not
//! corpus-cap Rust findings. A `.vb` cannot call Rust symbols; charging it into
//! `is_complete()` demotes every confident dead row in the repository.
//! (PowerShell itself now has a linked tree-sitter grammar and parses `Clean`.)

use devmap_analyze::*;
use devmap_extract::extract_file;
use devmap_resolve::Resolver;

#[test]
fn powershell_pattern_recovery_does_not_cap_rust_findings() {
    let extractions = vec![
        extract_file(
            "src/util.rs",
            "fn orphan() {}\n\nfn live() {}\n\nfn caller() {\n    live();\n}\n",
        ),
        extract_file(
            "install.vb",
            "' Pattern-recovered only\nSub InvokeInstall()\nEnd Sub\n",
        ),
    ];
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let summary = analyze(&extractions, &resolution);
    let coverage = extraction_coverage(&extractions);

    let orphan = summary
        .dead_symbols
        .iter()
        .find(|r| r.file_path == "src/util.rs" && r.symbol_name == "orphan")
        .expect("orphan must be reported");
    // Rust is off CONFIDENT_TIER_ELIGIBLE, so its confident branch publishes at
    // the unproven 0.4 with `confident_tier_unproven`. A coverage cap would
    // carry the coverage-loss reason instead; that is what this guards.
    assert!(
        (orphan.confidence - UNPROVEN_TIER_CONFIDENCE).abs() < 0.001
            && !orphan.is_exempt
            && orphan
                .exemption_reason
                .as_deref()
                .is_some_and(|r| r.starts_with(CONFIDENT_TIER_UNPROVEN)),
        "a .vb beside Rust must not coverage-cap Rust findings; \
         got confidence={} reason={:?}",
        orphan.confidence,
        orphan.exemption_reason
    );
    assert_eq!(
        coverage.pattern_recovered_files, 1,
        "pattern recovery is still charged in coverage_gaps; coverage={coverage:?}"
    );
    assert!(
        coverage.is_complete(),
        "a VB hole must not make a Rust corpus incomplete for capping: {coverage:?}"
    );
    assert!(
        coverage.is_complete_for("rust"),
        "Rust specifically must see a complete scan: {coverage:?}"
    );
    assert!(
        !language_can_reference("vb", "rust"),
        "fixture assumption: vb cannot reference rust"
    );
    assert!(
        !language_can_reference("powershell", "rust"),
        "powershell cannot reference rust either"
    );
}
