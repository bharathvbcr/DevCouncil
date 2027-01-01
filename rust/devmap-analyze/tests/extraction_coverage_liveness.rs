//! "Nothing calls it" is only evidence when calls were looked for — corpus-wide.
//!
//! `analyze_liveness` already applied that sentence to a parse-failed file's
//! *own* symbols (X6). The cross-file half was missing: a file that contributed
//! no call edges was also the only possible caller of somebody else's symbol,
//! and nothing downgraded findings about the files those lost edges pointed at.
//!
//! Measured before the fix, from the audit's fixture reproduced verbatim in
//! `a_lost_caller_is_not_confident_evidence_of_death` below: `lib.py::helper`
//! — called from `app.py` and from nowhere else — was reported at confidence
//! 0.9, which `code_graph.rs::confidence_label` renders `extracted`, the tier
//! `CLAUDE.md` tells agents to act on. A check that could not run produced a
//! maximum-confidence proposal to delete working code.
//!
//! Every test here asserts **both** directions. A degraded flag that is always
//! on is worth exactly as little as one that is always off, and a suite that
//! only pins the degraded case passes against code that reports degraded
//! unconditionally.

use devmap_analyze::*;
use devmap_extract::model::*;
use devmap_extract::{extract_file, extract_file_with_budget};
use devmap_resolve::Resolver;

/// `lib.py` declares `helper` and `dangling`; `app.py` imports and calls
/// `helper` and nothing else. `app.py` is `helper`'s only caller.
fn fixture() -> Vec<Extraction> {
    vec![
        extract_file(
            "lib.py",
            "def helper():\n    return 1\n\n\ndef dangling():\n    return 2\n",
        ),
        extract_file(
            "app.py",
            "from lib import helper\n\n\ndef main():\n    return helper()\n\n\nif __name__ == \"__main__\":\n    main()\n",
        ),
    ]
}

/// Turn an extraction into what the extractor produces when a parse is refused.
///
/// Shaped exactly as `refused_extraction` builds one (`treesitter.rs`): engine
/// `Unavailable`, the `File` node only, no imports, no calls, no wiring. Simply
/// overwriting `parse_outcome` and leaving the extracted calls in place would
/// be a fixture that cannot reproduce the defect at all — the resolver still
/// emits the call edge and `helper` still reports live.
fn refuse(ext: &mut Extraction) {
    ext.parse_outcome = ParseOutcome::Failed {
        reason: "forced parse failure".to_string(),
    };
    ext.engine = ExtractionEngine::Unavailable {
        requested_language: ext.language.clone(),
    };
    ext.symbols.retain(|sym| sym.kind == SymbolKind::File);
    ext.imports.clear();
    ext.calls.clear();
    ext.wiring.clear();
}

fn summarize(extractions: &[Extraction]) -> AnalysisSummary {
    let mut resolver = Resolver::new();
    resolver.index_extractions(extractions);
    let resolution = resolver.resolve_all(extractions).unwrap();
    analyze(extractions, &resolution)
}

fn finding<'a>(
    summary: &'a AnalysisSummary,
    file: &str,
    symbol: &str,
) -> Option<&'a DeadSymbolReport> {
    summary
        .dead_symbols
        .iter()
        .find(|report| report.file_path == file && report.symbol_name == symbol)
}

/// The OFF direction, and the one that makes every other test here mean
/// something: a corpus the extractor read completely reports `Ok` and keeps
/// the confident tier.
#[test]
fn a_fully_read_corpus_reports_ok_and_keeps_the_confident_tier() {
    let extractions = fixture();
    let summary = summarize(&extractions);

    assert!(
        matches!(summary.status, AnalysisStatus::Ok),
        "nothing failed to parse, so nothing may degrade the status: {:?}",
        summary.status
    );
    assert!(
        finding(&summary, "lib.py", "helper").is_none_or(|r| r.is_exempt),
        "`helper` is called from app.py: {:?}",
        summary.dead_symbols
    );

    let dangling = finding(&summary, "lib.py", "dangling")
        .expect("a symbol nothing calls must still be reported");
    // The confident branch, not the published 0.9: Python is off
    // `CONFIDENT_TIER_ELIGIBLE` and publishes it at 0.4 `confident_tier_unproven`.
    assert!(
        earned_confident_tier(dangling),
        "a complete scan must still reach the confident tier, or the cap has \
         replaced dead-code detection rather than qualified it: {dangling:?}"
    );
    assert_ne!(
        dangling.exemption_reason.as_deref(),
        Some(COVERAGE_LOSS_REASON),
        "a complete scan carries no coverage caveat: {dangling:?}"
    );
}

/// The audit's Q-1 fixture, verbatim.
///
/// Before the fix this produced `confidence: 0.9`, `exemption_reason: None`,
/// and `AnalysisStatus::Ok`.
#[test]
fn a_lost_caller_is_not_confident_evidence_of_death() {
    let mut extractions = fixture();
    refuse(&mut extractions[1]);
    let summary = summarize(&extractions);

    let reason = match &summary.status {
        AnalysisStatus::Partial { reason } => reason.clone(),
        other => panic!("a corpus with an unread file is not `ok`: {other:?}"),
    };
    assert!(
        reason.contains("1 file(s) failed to parse"),
        "the reason must size the hole, not merely assert one: {reason}"
    );

    let helper = finding(&summary, "lib.py", "helper")
        .expect("the lost edge makes `helper` look uncalled — it must still be listed");
    assert!(
        !helper.is_exempt,
        "hiding the finding would be its own lie: {helper:?}"
    );
    assert!(
        helper.confidence <= COVERAGE_LOSS_CONFIDENCE_CAP,
        "a check that could not run must not reach the confident tier: {helper:?}"
    );
    assert_eq!(
        helper.exemption_reason.as_deref(),
        Some(COVERAGE_LOSS_REASON),
        "the finding must say why it is not confident: {helper:?}"
    );

    // The cap is a ceiling over the whole non-exempt population, not a rule
    // about the one symbol whose caller was lost — nothing can tell which
    // findings the missing edges would have contradicted.
    let dangling = finding(&summary, "lib.py", "dangling").expect("still reported");
    assert!(dangling.confidence <= COVERAGE_LOSS_CONFIDENCE_CAP);
}

/// The over-fire guard, and the reason this counts through
/// `Extraction::is_parse_failure` rather than a bare `matches!`.
///
/// Markdown, JSON, YAML, config and HTML have no grammar and never will — 294
/// of this repository's 1,310 files. They report `ParseOutcome::Skipped` with
/// `ExtractionEngine::NotApplicable` (they once reported `Failed`, which is why
/// `is_parse_failure` also excludes `NotApplicable`). Counting those would mark
/// every build of every real repository degraded and cap every dead-code
/// finding in it, which is a flag carrying no information.
#[test]
fn a_prose_file_with_no_grammar_is_not_lost_coverage() {
    let mut extractions = fixture();
    let readme = extract_file("README.md", "# Title\n\nSome prose.\n");
    assert!(
        matches!(readme.parse_outcome, ParseOutcome::Skipped { .. }),
        "fixture assumption: prose reports Skipped — {:?}",
        readme.parse_outcome
    );
    assert!(
        matches!(readme.engine, ExtractionEngine::NotApplicable { .. }),
        "fixture assumption: prose records NotApplicable — {:?}",
        readme.engine
    );
    extractions.push(readme);

    let coverage = extraction_coverage(&extractions);
    assert_eq!(coverage.parse_failed_files, 0);
    assert_eq!(coverage.pattern_recovered_files, 0);
    assert_eq!(coverage.call_blind_files, 0);
    assert_eq!(coverage.import_blind_files, 0);
    assert_eq!(coverage.not_parsed_files, 0);
    assert_eq!(coverage.discovery_refused_files, 0);
    // Prose sits in **neither** side of the ratio, which is the stronger claim
    // and the one that matters now that `cap()` grades on it. In the numerator
    // it would mark every repository degraded; in the denominator it would
    // dilute the blind share with files nobody ever asked a grammar to read, so
    // adding a README to a broken repository would raise its confidence.
    assert_eq!(
        coverage.files_with_call_extraction, 2,
        "the two Python files are the corpus; the README is not part of the \
         question: {coverage:?}"
    );
    assert!(
        coverage.blind_by_language.is_empty(),
        "a README must not enter the capping map: {coverage:?}"
    );
    assert_eq!(
        coverage.covered_by_language.get("python").copied(),
        Some(2),
        "covered languages are the Python files only: {coverage:?}"
    );

    let summary = summarize(&extractions);
    assert!(
        matches!(summary.status, AnalysisStatus::Ok),
        "a README must not degrade the graph: {:?}",
        summary.status
    );
    let dangling = finding(&summary, "lib.py", "dangling").expect("still reported");
    assert!(
        earned_confident_tier(dangling),
        "and must not cap the confident tier: {dangling:?}"
    );
}

/// A pattern-recovered file loses call coverage too, and is counted apart.
///
/// `Fallback` extracts names and spans but, by construction, no calls and no
/// imports — so a `.proto` or `.ps1` calling a symbol contributes no evidence
/// that it is alive. Distinct from `Failed` because the two are different
/// claims and a reader deciding whether to act wants to know which.
#[test]
fn a_pattern_recovered_file_is_lost_call_coverage_and_is_counted_apart() {
    let mut extractions = fixture();
    extractions[1].parse_outcome = ParseOutcome::Fallback {
        reason: "no linked tree-sitter grammar".to_string(),
    };
    extractions[1].engine = ExtractionEngine::RegexFallback {
        requested_language: "python".to_string(),
    };
    extractions[1].imports.clear();
    extractions[1].calls.clear();

    let coverage = extraction_coverage(&extractions);
    assert_eq!(coverage.parse_failed_files, 0);
    assert_eq!(coverage.pattern_recovered_files, 1);
    assert_eq!(coverage.files_without_call_extraction(), 1);
    assert!(!coverage.is_complete());

    let summary = summarize(&extractions);
    let reason = match &summary.status {
        AnalysisStatus::Partial { reason } => reason.clone(),
        other => panic!("pattern recovery is not a complete scan: {other:?}"),
    };
    assert!(
        reason.contains("1 recovered by pattern"),
        "the two kinds of blindness must be reported apart: {reason}"
    );
    assert!(
        finding(&summary, "lib.py", "helper")
            .expect("listed")
            .confidence
            <= COVERAGE_LOSS_CONFIDENCE_CAP
    );
}

/// Both entry points report the same tiers.
///
/// `analyze_liveness` is a thin delegate over `analyze_liveness_with_coverage`;
/// if the cap moved into `analyze()` instead, a caller of the older function
/// would still be handed 0.9 findings from a corpus with a hole in it.
#[test]
fn both_liveness_entry_points_apply_the_same_cap() {
    let mut extractions = fixture();
    refuse(&mut extractions[1]);
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();

    let bare = analyze_liveness(&extractions, &resolution);
    let full = analyze_liveness_with_coverage(&extractions, &resolution, DiscoveryCoverage::none());

    assert_eq!(full.coverage.parse_failed_files, 1);
    assert_eq!(bare.len(), full.reports.len());
    for (left, right) in bare.iter().zip(full.reports.iter()) {
        assert_eq!(left.confidence, right.confidence);
        assert_eq!(left.symbol_name, right.symbol_name);
    }
    assert!(bare
        .iter()
        .filter(|report| !report.is_exempt)
        .all(|report| report.confidence <= COVERAGE_LOSS_CONFIDENCE_CAP));
}

// ---------------------------------------------------------------------------
// W0.2 — a clean parse in a language with no call extractor is a coverage hole
// ---------------------------------------------------------------------------
//
// The three gaps above all begin with a failure: a parse that did not finish, a
// grammar that was not linked, a walk that refused a file. CFML and Terraform
// fail at none of them. They parse `Clean`, `is_parse_failure` is false, and
// `Fallback` never matches. HCL records a function-call site (`lower`) so the
// resolver can name it on the unresolved ledger. The language capability still
// omits Calls, so `is_call_blind` stays true and the file is not a complete
// scan. CFML still pushes no call.
//
// Measured against the pre-change kernel, `probe.cfm`'s and `probe.tf`'s
// symbols were reported at confidence 0.9 with `exemption_reason: None`, which
// `confidence_label` renders `extracted` — the tier whose contract is "safe to
// act on". That is the same maximum-confidence-from-a-check-that-did-not-run
// shape as Q-1, arriving through a door the coverage machinery had no way to
// see.

/// Terraform: parses `Clean`, extracts references, and records function calls
/// while the language stays call-blind.
const TERRAFORM: &str = r#"module "helper" {
  source = "./helper"
}

resource "aws_s3_bucket" "b" {
  bucket = lower(var.name)
}
"#;

/// CFML: parses `Clean` and extracts nothing at all.
const CFML: &str = r#"<cfscript>
    component Widget {
        function render() {
            return help(this.name);
        }
    }
</cfscript>
"#;

/// The language really is call-blind, and really does parse cleanly.
///
/// CFML still has no call arm and stays `is_call_blind`, which is why the tier
/// tests below still cap confidence. Terraform (`hcl`) now has a call extractor
/// (`langcalls::hcl`) that records both `function_call` and static `module`
/// invocations, so it is no longer call-blind.
#[test]
fn the_call_blind_fixtures_parse_clean_and_extract_no_calls() {
    let cfml = extract_file("Widget.cfm", CFML);
    assert!(
        matches!(cfml.parse_outcome, ParseOutcome::Clean),
        "Widget.cfm must parse cleanly, or it would be charged as a parse \
         failure and this whole class of hole would already be covered: {:?}",
        cfml.parse_outcome
    );
    assert!(
        !cfml.is_parse_failure(),
        "Widget.cfm must not read as a parse failure"
    );
    assert!(
        cfml.is_call_blind(),
        "Widget.cfm must stay call-blind until CFML gains a call extractor"
    );
    assert!(cfml.calls.is_empty(), "CFML still has no call extractor");
    assert_eq!(
        cfml.symbols
            .iter()
            .filter(|s| s.kind != SymbolKind::File)
            .count(),
        0,
        "CFML extracts no declarations at all; if that changes, its symbols \
         become reportable and the call-blind cap is what stands between them \
         and the `extracted` tier"
    );

    let terraform = extract_file("main.tf", TERRAFORM);
    assert!(matches!(terraform.parse_outcome, ParseOutcome::Clean));
    assert!(
        !terraform.is_call_blind(),
        "Terraform now has a full call extractor (function calls + static module invocations)"
    );
    let calls: Vec<(&str, &str)> = terraform
        .calls
        .iter()
        .map(|call| {
            (
                call.callee_name.as_str(),
                call.caller_symbol.as_deref().unwrap_or(""),
            )
        })
        .collect();
    assert_eq!(
        calls,
        [
            ("helper", "main.tf::module.helper"),
            ("lower", "main.tf::resource.aws_s3_bucket.b"),
        ],
        "HCL records both static module invocations and function calls"
    );
    assert!(
        terraform.symbols.len() > 1,
        "Terraform declares block symbols"
    );
}

/// A pure-CFML (call-blind) corpus yields no `extracted`-tier findings, and says why.
///
/// This test was written against Terraform, which was call-blind until
/// `langcalls::hcl` landed. Repointing it at CFML (with a declared symbol so
/// the tier-cap loop is non-vacuous) keeps the call-blind invariant under test.
#[test]
fn a_call_blind_corpus_cannot_reach_the_confident_tier() {
    let mut cfml = extract_file("Widget.cfm", CFML);
    let mut render = cfml.symbols[0].clone();
    render.name = "render".to_string();
    render.qualified_name = "Widget.cfm::render".to_string();
    render.kind = SymbolKind::Function;
    render.is_exported = false;
    cfml.symbols.push(render);
    let extractions = vec![cfml];
    let summary = summarize(&extractions);

    let reason = match &summary.status {
        AnalysisStatus::Partial { reason } => reason.clone(),
        other => panic!(
            "a corpus whose only language has no call extractor is not a complete scan: {other:?}"
        ),
    };
    assert!(
        reason.contains("no call extractor at all"),
        "the status must name the blindness as permanent, not as a transient \
         coverage loss: {reason}"
    );

    assert!(
        summary.dead_symbols.iter().any(|r| !r.is_exempt),
        "fixture must produce a non-exempt dead symbol so the cap loop is not vacuous"
    );
    for report in summary.dead_symbols.iter().filter(|r| !r.is_exempt) {
        assert!(
            report.confidence <= COVERAGE_LOSS_CONFIDENCE_CAP,
            "an `extracted`-tier finding in a call-blind file: {report:?}"
        );
        assert_eq!(
            report.exemption_reason.as_deref(),
            Some(CALL_BLIND_REASON),
            "a call-blind finding must name its own blindness, not the \
             corpus-level coverage loss: {report:?}"
        );
    }
}

/// The same, for CFML, plus the counter.
#[test]
fn a_cfml_file_is_charged_as_call_blind() {
    let extractions = vec![extract_file("Widget.cfm", CFML)];
    let outcome = {
        let mut resolver = Resolver::new();
        resolver.index_extractions(&extractions);
        let resolution = resolver.resolve_all(&extractions).unwrap();
        analyze_liveness_with_coverage(&extractions, &resolution, DiscoveryCoverage::none())
    };

    assert_eq!(outcome.coverage.call_blind_files, 1);
    assert_eq!(
        outcome.coverage.import_blind_files, 0,
        "CFML used to be both. W0.3 move 2 reads `template=\"…\"`, so its \
         imports are no longer missing — its *calls* still are, and the two \
         are charged separately precisely so one can be fixed without the \
         other silently going with it"
    );
    assert_eq!(
        outcome.coverage.parse_failed_files, 0,
        "a clean parse must not be charged as a failure; the two are different \
         facts and a reader acts on them differently"
    );
    assert!(!outcome.coverage.is_complete());
    assert_eq!(outcome.coverage.files_without_call_extraction(), 1);
}

/// The OFF direction, and the one that keeps the gate from swallowing the tree.
///
/// Prose and data formats declare no capabilities either, and they outnumber
/// source files in most repositories — 294 of this one's 1,310. If the
/// call-blind charge were driven by capability alone rather than by "a grammar
/// actually read this file", `is_complete()` would be false on every corpus in
/// existence and the cap would fire on every finding, which is indistinguishable
/// from having deleted dead-code detection.
#[test]
fn prose_and_data_files_are_not_call_blind() {
    let mut extractions = fixture();
    extractions.push(extract_file("README.md", "# Title\n\nProse.\n"));
    extractions.push(extract_file("package-lock.json", "{\"a\": 1}\n"));
    extractions.push(extract_file("ci.yaml", "steps:\n  - run: make\n"));

    let outcome = {
        let mut resolver = Resolver::new();
        resolver.index_extractions(&extractions);
        let resolution = resolver.resolve_all(&extractions).unwrap();
        analyze_liveness_with_coverage(&extractions, &resolution, DiscoveryCoverage::none())
    };

    assert_eq!(
        outcome.coverage.call_blind_files, 0,
        "a `.md` is not a call-extraction hole; no grammar was ever wanted for it"
    );
    assert_eq!(outcome.coverage.import_blind_files, 0);
    assert!(
        outcome.coverage.is_complete(),
        "a Python corpus with a README must still report a complete scan: {:?}",
        outcome.coverage
    );

    let dangling = outcome
        .reports
        .iter()
        .find(|r| r.file_path == "lib.py" && r.symbol_name == "dangling")
        .expect("the uncalled symbol must still be reported");
    assert!(
        earned_confident_tier(dangling),
        "adding a README must not demote a finding about Python: {dangling:?}"
    );
}

/// A pattern-recovered file is charged once, not twice.
///
/// `.vb` reaches `RegexFallback`, which extracts no calls and no imports — so
/// it satisfies the call-blind predicate on capability alone. It is already
/// charged as `PatternRecovered`, and charging it again would report two holes
/// where the file has one, inflating `files_without_call_extraction()` past the
/// number of files that actually have a hole.
#[test]
fn a_pattern_recovered_file_is_not_also_charged_as_call_blind() {
    let extractions = vec![extract_file(
        "build.vb",
        "Sub Render()\n  Help()\nEnd Sub\n",
    )];
    let outcome = {
        let mut resolver = Resolver::new();
        resolver.index_extractions(&extractions);
        let resolution = resolver.resolve_all(&extractions).unwrap();
        analyze_liveness_with_coverage(&extractions, &resolution, DiscoveryCoverage::none())
    };

    assert_eq!(outcome.coverage.pattern_recovered_files, 1);
    assert_eq!(
        outcome.coverage.call_blind_files, 0,
        "double-charged: one file, two holes reported"
    );
    assert_eq!(outcome.coverage.files_without_call_extraction(), 1);
}

/// Import-blindness must not demote a dead-code verdict.
///
/// A C# corpus is import-blind — `using System;` names a namespace, not a
/// file, so there is nothing for an extractor to resolve and W0.3 move 2
/// declined the language on purpose — but its calls are extracted normally,
/// and the dead-symbol verdict rests on call edges. Folding import-blindness
/// into `is_complete()` would cap every finding in every such repository at
/// `ambiguous`, for a blindness the verdict does not rest on. It is charged,
/// published, and consumed by `unwired_candidates` instead.
///
/// This test was written against Java, which was import-blind until W0.3 move
/// 2 and is not any more. Repointing it at C# rather than deleting it keeps the
/// invariant under test — the two blindnesses stay independent — and C# is one
/// of the four languages whose exclusion is a documented decision rather than a
/// gap waiting to close, so the fixture will not rot the same way.
#[test]
fn import_blindness_is_charged_without_capping_the_call_verdict() {
    // SQL is import-blind while extracting calls; C# alongside it verifies that
    // import blindness in the corpus never caps call-based dead-code verdicts.
    let extractions = vec![
        extract_file(
            "A.cs",
            "using System;\n\nclass A {\n  private void Used() {}\n  \
             private void Unused() {}\n  private void Run() { Used(); }\n}\n",
        ),
        extract_file("queries/report.sql", "SELECT helper(name) FROM widgets;\n"),
    ];
    let outcome = {
        let mut resolver = Resolver::new();
        resolver.index_extractions(&extractions);
        let resolution = resolver.resolve_all(&extractions).unwrap();
        analyze_liveness_with_coverage(&extractions, &resolution, DiscoveryCoverage::none())
    };

    assert_eq!(outcome.coverage.import_blind_files, 1);
    assert_eq!(
        outcome.coverage.call_blind_files, 0,
        "SQL and C# both extract calls; only SQL imports are missing"
    );
    assert!(
        outcome.coverage.is_complete(),
        "import blindness is not a call-coverage hole: {:?}",
        outcome.coverage
    );
    assert!(
        outcome
            .reports
            .iter()
            .any(|r| r.symbol_name.contains("Unused")
                && !r.is_exempt
                && r.confidence > COVERAGE_LOSS_CONFIDENCE_CAP),
        "a genuinely uncalled C# method must still reach the confident tier: {:?}",
        outcome.reports
    );
}

/// A skipped file is charged to its own counter, named in the inventory, and
/// does not degrade the corpus.
///
/// Three separate claims, and each one is a way the fix could have gone wrong:
///
/// * Charged to `parse_failed_files` would have re-told the lie the `Skipped`
///   outcome exists to stop — a vendored bundle reported, permanently, as a
///   file the extractor tried and failed to read.
/// * Charged nowhere would have been worse and quieter. Before
///   `ExtractionGap::NotParsed` existed the file matched no arm of
///   `extraction_gaps` and fell out of the inventory entirely, so a file
///   nothing read counted as a file whose calls were looked for. That is the
///   silence `discovery_refused_files` was added to break.
/// * Folded into `is_complete()` it would cap every dead-code finding in every
///   repository that vendors one minified bundle — for a file already exempt
///   from liveness through `WiringKind::Vendored`. `import_blind_files` is kept
///   out of `is_complete()` for exactly this trade.
#[test]
fn a_skipped_file_is_counted_apart_and_does_not_degrade_the_corpus() {
    let mut extractions = fixture();
    skip(&mut extractions[1]);

    let coverage = extraction_coverage(&extractions);
    assert_eq!(
        coverage.not_parsed_files, 1,
        "the decision must be visible somewhere"
    );
    assert_eq!(
        coverage.parse_failed_files, 0,
        "nothing failed; reporting a skip as a parse failure is the defect"
    );
    assert_eq!(coverage.pattern_recovered_files, 0);
    assert_eq!(
        coverage.files_without_call_extraction(),
        1,
        "it really did contribute no call edges — that part is a fact"
    );
    assert!(
        coverage.is_complete(),
        "a vendored bundle nobody wanted parsed is not a reason to distrust \
         every finding in the repository"
    );
    assert!(coverage.degraded_reason().is_none());

    let gaps = extraction_gaps(&extractions);
    let named: Vec<&str> = gaps
        .iter()
        .filter(|entry| entry.gap == ExtractionGap::NotParsed)
        .map(|entry| entry.path.as_str())
        .collect();
    assert_eq!(
        named,
        vec!["app.py"],
        "the inventory must name the file, not just count it"
    );
}

/// The reason a reader sees never says "Parse failed" about a file nobody
/// parsed.
///
/// `is_parse_failed` covers `Skipped` — deliberately, because "nothing calls
/// it" is only evidence when calls were looked for — and that guard also feeds
/// the exemption string printed beside the file. Sharing the guard without
/// splitting the sentence would have put the word "failed" back on exactly the
/// file this outcome was introduced to stop calling a failure.
#[test]
fn a_skipped_file_is_never_described_as_a_parse_failure() {
    let mut extractions = fixture();
    skip(&mut extractions[0]);

    let summary = summarize(&extractions);
    let reasons: Vec<&str> = summary
        .dead_symbols
        .iter()
        .filter(|report| report.file_path == "lib.py")
        .filter_map(|report| report.exemption_reason.as_deref())
        .collect();
    for reason in &reasons {
        assert!(
            !reason.contains("Parse failed"),
            "a file nobody handed to a grammar must not be reported as a parse \
             failure, got {reason:?}"
        );
    }

    for entry in extraction_gaps(&extractions) {
        if entry.gap == ExtractionGap::NotParsed {
            assert!(
                entry.reason.contains("minified"),
                "the inventory entry must carry the extractor's own reason, got {:?}",
                entry.reason
            );
        }
    }
}

/// Shape a file the way `skipped_extraction` does: engine `NotApplicable`, the
/// `File` node only, nothing claimed.
///
/// Mirrors `refuse` above, and for the same reason — leaving the extracted
/// calls in place would give the resolver its edge back and make the fixture
/// unable to reproduce anything.
fn skip(ext: &mut Extraction) {
    ext.parse_outcome = ParseOutcome::Skipped {
        reason: "not parsed: minified bundle, whose only declarations are a \
                 minifier's mangled names"
            .to_string(),
    };
    ext.engine = ExtractionEngine::NotApplicable {
        language: ext.language.clone(),
    };
    ext.symbols.retain(|sym| sym.kind == SymbolKind::File);
    ext.imports.clear();
    ext.calls.clear();
}

/// A pattern-recovered file in an unrelated language is inventory-charged but
/// does not demote Python findings. Same thesis as `powershell_coverage_cap.rs`,
/// pinned here so the coverage suite cannot regress the language-scoped rule
/// independently.
#[test]
fn a_powershell_recovery_does_not_cap_python_findings() {
    let mut extractions = fixture();
    extractions.push(extract_file("install.vb", "Sub InvokeInstall()\nEnd Sub\n"));
    let coverage = extraction_coverage(&extractions);
    assert_eq!(coverage.pattern_recovered_files, 1);
    assert!(
        coverage.is_complete(),
        "vb beside python must leave the corpus complete for capping: {coverage:?}"
    );
    assert!(coverage.is_complete_for("python"));

    let summary = summarize(&extractions);
    let dangling = finding(&summary, "lib.py", "dangling").expect("still reported");
    assert!(
        earned_confident_tier(dangling),
        "a .vb must not demote a Python orphan: {dangling:?}"
    );
}

/// 2026-11-17, Opus review of 7767f7cf. Past `MAX_FILE_CALLS` the extractor
/// keeps a prefix of a file's calls, so every callee reached only from the cut
/// part has lost its caller. The cut used to live only in `diagnostics`, which
/// `for_durable_store()` clears before the payload is stored: a build that
/// re-resolves from cached payloads (an epoch move, a full rewrite) then saw a
/// clean file, and the coverage row written from the fresh extraction was gone.
/// The cut now rides on `parse_outcome`, which is stored, the way the notebook
/// and embedded extractors carry theirs. This asserts on the STORED form.
/// Wide enough that no CI runner's slowness decides a fixture's extraction.
const FIXTURE_PARSE_BUDGET: std::time::Duration = std::time::Duration::from_secs(180);

#[test]
fn a_file_whose_calls_were_cut_at_the_ceiling_reports_a_call_cap_gap_once_stored() {
    let ceiling = devmap_extract::treesitter::MAX_FILE_CALLS;
    let mut source = String::from("fn f() {\n");
    for _ in 0..(ceiling + 2) {
        source.push_str("other();");
    }
    source.push_str("\n}\nfn other() {}\nfn orphan() {}\n");
    // This test is about the call ceiling, not about parse speed, so the file
    // gets a budget no runner reaches. Under the default 5 s one a loaded macOS
    // CI runner refuses this file outright (a budget refusal keeps no calls at
    // all), and the test then measured the clock, not the ceiling.
    let fresh = extract_file_with_budget("big.rs", &source, FIXTURE_PARSE_BUDGET);
    assert!(
        !fresh.is_budget_refusal(),
        "precondition: the fixture must not be refused for budget, or it never reaches the \
         ceiling: {:?}",
        fresh.parse_outcome
    );
    assert!(
        matches!(
            fresh.parse_outcome,
            devmap_extract::model::ParseOutcome::Clean
        ),
        "a syntactically valid file over MAX_FILE_CALLS must stay Clean: {:?}",
        fresh.parse_outcome
    );
    assert_eq!(
        fresh.calls.len(),
        ceiling,
        "precondition: the file must really have been cut at the ceiling"
    );
    assert_eq!(
        fresh.calls_truncated.as_ref().map(|t| t.dropped_calls),
        Some(2)
    );

    let fresh_gaps = extraction_gaps(std::slice::from_ref(&fresh));
    let stored = vec![fresh.for_durable_store()];
    assert!(
        stored[0].diagnostics.is_empty(),
        "precondition: the stored form carries no diagnostics, so the cut cannot ride on them"
    );
    let stored_gaps = extraction_gaps(&stored);
    assert_eq!(
        fresh_gaps, stored_gaps,
        "fresh and stored extractions must produce identical coverage gaps"
    );
    assert!(
        !stored_gaps
            .iter()
            .any(|gap| gap.gap == ExtractionGap::PartialParse),
        "a syntactically valid call-capped file must not emit PartialParse: {stored_gaps:?}"
    );
    let call_gap = stored_gaps
        .iter()
        .find(|gap| gap.path == "big.rs" && gap.gap == ExtractionGap::CallBlind)
        .expect("a stored file whose calls were cut must emit a call-cap gap");
    assert!(
        !call_gap.reason.contains("ERROR/MISSING"),
        "call-cap gap must not blame tree-sitter ERROR/MISSING nodes: {}",
        call_gap.reason
    );
    assert!(
        call_gap.reason.contains("2 call site(s) were dropped"),
        "call-cap gap must name the dropped call count: {}",
        call_gap.reason
    );

    let mut resolver = Resolver::new();
    resolver.index_extractions(&stored);
    let resolution = resolver.resolve_all(&stored).unwrap();
    let outcome = analyze_liveness_with_coverage(&stored, &resolution, DiscoveryCoverage::none());
    assert_eq!(
        outcome.coverage.partial_parse_files, 0,
        "call-cap truncation must not be counted as a partial parse: {:?}",
        outcome.coverage
    );
    assert_eq!(
        outcome.coverage.call_blind_files, 1,
        "the stored call cut must be counted as a call-coverage gap: {:?}",
        outcome.coverage
    );
    assert!(
        !outcome.coverage.is_complete_for("rust"),
        "dead-code confidence capping must stay active for Rust when calls are truncated: {:?}",
        outcome.coverage
    );
}

#[test]
fn valid_rust_file_with_30002_calls_is_clean_with_zero_gaps() {
    let mut source = String::from("pub fn run() {\n");
    for _ in 0..30_002 {
        source.push_str("helper();");
    }
    source.push_str("\n}\npub fn helper() {}\n");

    let fresh = extract_file_with_budget("land_queue.rs", &source, FIXTURE_PARSE_BUDGET);
    assert!(
        matches!(
            fresh.parse_outcome,
            devmap_extract::model::ParseOutcome::Clean
        ),
        "30,002 calls must stay ParseOutcome::Clean: {:?}",
        fresh.parse_outcome
    );
    assert_eq!(
        fresh.calls.len(),
        30_002,
        "all 30,002 tail calls must be retained"
    );
    assert!(fresh.calls_truncated.is_none());

    let stored = vec![fresh.for_durable_store()];
    let gaps = extraction_gaps(&stored);
    assert!(
        gaps.is_empty(),
        "valid 30,002-call Rust file must produce zero coverage gaps: {gaps:?}"
    );
    let coverage = extraction_coverage(&stored);
    assert!(
        coverage.is_complete(),
        "coverage must be complete for valid 30,002-call Rust file: {coverage:?}"
    );
}

#[test]
fn file_with_real_syntax_error_and_call_cap_records_both_without_double_counting() {
    let ceiling = devmap_extract::treesitter::MAX_FILE_CALLS;
    let mut source = String::from("fn broken( {\n}\nfn run() {\n");
    for _ in 0..(ceiling + 3) {
        source.push_str("other();");
    }
    source.push_str("\n}\nfn other() {}\n");

    let fresh = extract_file_with_budget("both.rs", &source, FIXTURE_PARSE_BUDGET);
    let devmap_extract::model::ParseOutcome::Partial { error_ranges, .. } = &fresh.parse_outcome
    else {
        panic!(
            "real syntax error must still produce ParseOutcome::Partial: {:?}",
            fresh.parse_outcome
        );
    };
    assert!(
        error_ranges.iter().all(|r| r.end_byte < source.len()),
        "error_ranges must hold only real syntax errors, not a synthetic call-cap tail: {error_ranges:?}"
    );
    assert_eq!(
        fresh.calls_truncated.as_ref().map(|t| t.dropped_calls),
        Some(3)
    );

    let stored = vec![fresh.for_durable_store()];
    let gaps = extraction_gaps(&stored);
    assert!(
        gaps.iter()
            .any(|g| g.path == "both.rs" && g.gap == ExtractionGap::PartialParse),
        "real syntax error must still emit PartialParse: {gaps:?}"
    );
    assert!(
        gaps.iter().any(|g| g.path == "both.rs"
            && g.gap == ExtractionGap::CallBlind
            && g.reason.contains("3 call site(s) were dropped")),
        "call-cap truncation must also emit a CallBlind gap: {gaps:?}"
    );

    let coverage = extraction_coverage(&stored);
    assert_eq!(coverage.call_blind_files, 1);
    assert_eq!(coverage.blind_by_language.get("rust").copied(), Some(1));
    assert_eq!(coverage.files_with_call_extraction, 0);
}
