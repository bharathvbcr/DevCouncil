#!/usr/bin/env python3
"""Pytest suite for the multi-language PR review benchmark and competitor parity matrix.

Designed as a failing-before-fix suite covering:
  1. Corpus manifest schema, 5-language coverage, categories, and pinned fixtures.
  2. Strict `file:line` citation and evidence snippet enforcement on reviewer findings.
  3. Non-pass error/timeout/skipped classification (`infra_failures` never inflate
     pass rates or reduce FP/PR).
  4. Repeated-run (`n >= 3`) spread (median, IQR, p50/p95, percentile bootstrap 95% CI),
     degeneracy warnings (`ci_degeneracy`), and paired deltas (`aligned_deltas`).
  5. Dated competitor parity matrix (`docs/parity/pr-review.md`) coverage and
     `unverified` / ISO-date enforcement.
  6. End-to-end CLI execution producing `records.json` and `summary.json`.
"""
from __future__ import annotations

import json
import math
import re
import subprocess
import sys
from pathlib import Path

import pytest

BENCH_DIR = Path(__file__).resolve().parent
REPO_ROOT = BENCH_DIR.parent
CORPUS_DIR = BENCH_DIR / "pr_review_corpus"
MANIFEST_PATH = CORPUS_DIR / "manifest.json"
HARNESS_PATH = BENCH_DIR / "pr_review_bench.py"
PARITY_DOC_PATH = REPO_ROOT / "docs" / "parity" / "pr-review.md"

REQUIRED_LANGUAGES = {"go", "rust", "typescript", "python", "java"}
REQUIRED_CATEGORIES = {"injected", "historical", "clean_control"}
VALID_SEVERITIES = {"critical", "high", "medium", "low"}
SHA40_RE = re.compile(r"^[0-9a-f]{40}$")
ISO_DATE_RE = re.compile(r"\b20\d{2}-\d{2}-\d{2}\b")

REQUIRED_COMPETITORS = [
    "CodeRabbit",
    "Greptile",
    "Cursor Bugbot",
    "GitHub Copilot code review",
    "Graphite Reviewer",
]


def _import_harness():
    if not HARNESS_PATH.is_file():
        pytest.fail(f"PR review benchmark harness does not exist yet: {HARNESS_PATH}")
    if str(BENCH_DIR) not in sys.path:
        sys.path.insert(0, str(BENCH_DIR))
    import pr_review_bench  # type: ignore[import-not-found]

    return pr_review_bench


# ---------------------------------------------------------------------------
# 1. Corpus schema & 5-language coverage
# ---------------------------------------------------------------------------


def test_corpus_manifest_exists_and_valid_schema() -> None:
    assert MANIFEST_PATH.is_file(), f"Missing corpus manifest: {MANIFEST_PATH}"
    manifest = json.loads(MANIFEST_PATH.read_text(encoding="utf-8"))
    assert isinstance(manifest, dict)
    assert manifest.get("schema_version") == 1
    assert isinstance(manifest.get("corpus_version"), str) and manifest["corpus_version"]
    cases = manifest.get("cases")
    assert isinstance(cases, list) and len(cases) >= 15

    bench = _import_harness()
    errors = bench.validate_corpus_manifest(manifest, corpus_dir=CORPUS_DIR)
    assert errors == [], f"Corpus validation failed: {errors}"


def test_corpus_covers_all_five_languages_and_all_categories() -> None:
    manifest = json.loads(MANIFEST_PATH.read_text(encoding="utf-8"))
    cases = manifest["cases"]

    by_lang: dict[str, set[str]] = {lang: set() for lang in REQUIRED_LANGUAGES}
    seen_ids: set[str] = set()
    for case in cases:
        cid = case["id"]
        assert cid not in seen_ids, f"Duplicate case id: {cid}"
        seen_ids.add(cid)

        lang = case["language"]
        cat = case["category"]
        assert lang in REQUIRED_LANGUAGES, f"Unexpected language: {lang}"
        assert cat in REQUIRED_CATEGORIES, f"Unexpected category: {cat}"
        by_lang[lang].add(cat)

        assert case.get("is_public_oss") is True, f"{cid}: must be public OSS"
        assert SHA40_RE.match(case["base_sha"]), f"{cid}: invalid base_sha"
        assert SHA40_RE.match(case["head_sha"]), f"{cid}: invalid head_sha"
        assert case["base_sha"] != case["head_sha"], f"{cid}: base_sha == head_sha"

        fixture_path = CORPUS_DIR / case["diff_fixture"]
        assert fixture_path.is_file(), f"{cid}: missing diff fixture {fixture_path}"

        defects = case["ground_truth_defects"]
        if cat == "clean_control":
            assert defects == [], f"{cid}: clean_control must have 0 ground_truth_defects"
        else:
            assert len(defects) >= 1, f"{cid}: {cat} case must have >= 1 defect"
            for d in defects:
                assert d["file"] and not d["file"].startswith("/") and ".." not in d["file"]
                assert isinstance(d["start_line"], int) and d["start_line"] >= 1
                assert isinstance(d["end_line"], int) and d["end_line"] >= d["start_line"]
                assert d["severity"] in VALID_SEVERITIES
                assert isinstance(d["bug_class"], str) and d["bug_class"].strip()
                assert isinstance(d["evidence_rationale"], str) and len(d["evidence_rationale"].strip()) >= 10

    for lang, cats in by_lang.items():
        assert cats == REQUIRED_CATEGORIES, f"Language {lang} missing categories: {REQUIRED_CATEGORIES - cats}"


# ---------------------------------------------------------------------------
# 2. Strict file:line citation & evidence checks
# ---------------------------------------------------------------------------


def test_finding_citation_validation_rejects_missing_file_line_or_evidence() -> None:
    bench = _import_harness()

    valid = {
        "file": "pkg/auth/verify.go",
        "line": 42,
        "end_line": 44,
        "severity": "high",
        "evidence_snippet": "if token == nil { return nil }",
    }
    ok, reason = bench.validate_finding(valid)
    assert ok, f"Expected valid finding to pass, got: {reason}"

    invalid_cases = [
        {"line": 42, "severity": "high", "evidence_snippet": "x"},
        {"file": "", "line": 42, "severity": "high", "evidence_snippet": "x"},
        {"file": "../escape.go", "line": 42, "severity": "high", "evidence_snippet": "x"},
        {"file": "pkg/auth/verify.go", "line": 0, "severity": "high", "evidence_snippet": "x"},
        {"file": "pkg/auth/verify.go", "line": -3, "severity": "high", "evidence_snippet": "x"},
        {"file": "pkg/auth/verify.go", "line": 42, "end_line": 40, "severity": "high", "evidence_snippet": "x"},
        {"file": "pkg/auth/verify.go", "line": 42, "severity": "high", "evidence_snippet": ""},
        {"file": "pkg/auth/verify.go", "line": 42, "severity": "high", "evidence_snippet": "   "},
        {"file": "pkg/auth/verify.go", "line": 42, "severity": "high"},
    ]
    for bad in invalid_cases:
        ok, reason = bench.validate_finding(bad)
        assert not ok, f"Expected finding to be rejected: {bad}"
        assert reason


def test_unanchored_findings_are_rejected_and_not_scored_as_true_positives() -> None:
    bench = _import_harness()
    gt = [
        {
            "id": "d1",
            "file": "src/handler.py",
            "start_line": 20,
            "end_line": 22,
            "bug_class": "sql_injection",
            "severity": "critical",
            "evidence_rationale": "Raw string interpolation in SQL query.",
        }
    ]
    findings = [
        # Missing evidence snippet -> must be rejected, NOT counted as TP
        {"file": "src/handler.py", "line": 21, "severity": "critical", "evidence_snippet": ""},
        # Missing line -> must be rejected
        {"file": "src/handler.py", "severity": "critical", "evidence_snippet": "cursor.execute(f'...')"},
    ]
    scored = bench.score_pr_findings(findings, gt)
    assert scored["tp"] == 0
    assert scored["fn"] == 1
    assert scored["rejected_findings"] == 2


# ---------------------------------------------------------------------------
# 3. Non-pass error & timeout handling
# ---------------------------------------------------------------------------


def test_infra_failures_and_timeouts_never_inflate_pass_rate_or_reduce_fp_per_pr() -> None:
    bench = _import_harness()

    # 1 usable PR with 1 FP (so true FP/PR = 1.0, recall = 0.0)
    # plus 2 infra failures and 2 timeouts (if naively counted as 0-FP runs,
    # FP/PR would falsely drop to 1/5 = 0.2).
    records = [
        {
            "arm": "test_arm",
            "case_id": "go-1",
            "rep": 0,
            "status": "ok",
            "stop_reason": "ok",
            "errors": [],
            "tokens_used": 500,
            "tp": 0,
            "fp": 1,
            "fn": 1,
            "severity_matches": 0,
            "rejected_findings": 0,
            "wall_clock_latency_s": 1.2,
            "cost_usd": 0.02,
        },
        {
            "arm": "test_arm",
            "case_id": "go-2",
            "rep": 0,
            "status": "infra_error",
            "stop_reason": "error:Http500",
            "errors": ["HTTP 500 Internal Server Error"],
            "tokens_used": 0,
            "tp": 0,
            "fp": 0,
            "fn": 0,
            "severity_matches": 0,
            "rejected_findings": 0,
            "wall_clock_latency_s": 0.3,
            "cost_usd": 0.0,
        },
        {
            "arm": "test_arm",
            "case_id": "go-3",
            "rep": 0,
            "status": "infra_error",
            "stop_reason": "error:AccountRefused",
            "errors": ["HTTP 402 Payment Required"],
            "tokens_used": 0,
            "tp": 0,
            "fp": 0,
            "fn": 0,
            "severity_matches": 0,
            "rejected_findings": 0,
            "wall_clock_latency_s": 0.1,
            "cost_usd": 0.0,
        },
        {
            "arm": "test_arm",
            "case_id": "rust-1",
            "rep": 0,
            "status": "timeout",
            "stop_reason": "wall_timeout",
            "errors": ["reviewer timed out after 60s"],
            "tokens_used": 0,
            "tp": 0,
            "fp": 0,
            "fn": 0,
            "severity_matches": 0,
            "rejected_findings": 0,
            "wall_clock_latency_s": 60.0,
            "cost_usd": 0.0,
        },
        {
            "arm": "test_arm",
            "case_id": "py-1",
            "rep": 0,
            "status": "skipped",
            "stop_reason": "skipped:missing_credentials",
            "errors": ["API key unset"],
            "tokens_used": 0,
            "tp": 0,
            "fp": 0,
            "fn": 0,
            "severity_matches": 0,
            "rejected_findings": 0,
            "wall_clock_latency_s": 0.0,
            "cost_usd": 0.0,
        },
    ]

    summary = bench.summarize_arm("test_arm", records, repeats=1, rng_seed=0)
    assert summary["usable_runs"] == 1
    assert summary["infra_failures"]["count"] == 3  # 2 infra errors + 1 timeout
    assert summary["skipped_runs"]["count"] == 1
    # FP/PR must be 1.0 (1 FP / 1 usable PR), NOT 1/5 = 0.2
    assert math.isclose(summary["metrics"]["fp_per_pr"]["median"], 1.0, rel_tol=1e-9)
    assert math.isclose(summary["metrics"]["recall"]["median"], 0.0, rel_tol=1e-9)


# ---------------------------------------------------------------------------
# 4. n >= 3 spread, bootstrap CI, degeneracy, and paired deltas
# ---------------------------------------------------------------------------


def test_repeats_below_three_is_rejected_by_cli(tmp_path: Path) -> None:
    assert HARNESS_PATH.is_file(), f"Missing harness: {HARNESS_PATH}"
    proc = subprocess.run(
        [sys.executable, str(HARNESS_PATH), "--repeats", "2", "--out", str(tmp_path)],
        capture_output=True,
        text=True,
    )
    assert proc.returncode != 0, "Expected --repeats 2 to fail because n >= 3 is required"
    assert "3" in (proc.stderr + proc.stdout)


def test_stats_helpers_bootstrap_ci_iqr_degeneracy_and_aligned_deltas() -> None:
    bench = _import_harness()

    # Bootstrap CI + IQR on n=3 spread
    xs = [0.6, 0.8, 1.0]
    mean_val, lo, hi = bench.bootstrap_ci(xs, n_boot=2000, alpha=0.05, rng_seed=42)
    assert math.isclose(mean_val, 0.8, rel_tol=1e-9)
    assert 0.6 <= lo <= mean_val <= hi <= 1.0
    assert bench.ci_degeneracy(xs) is None
    assert math.isclose(bench.iqr(xs), 0.2, rel_tol=1e-9)

    # Zero-variance sample must emit degeneracy warning
    flat = [1.0, 1.0, 1.0]
    warning = bench.ci_degeneracy(flat)
    assert warning is not None and "no observed variance" in warning

    # Weighted mean matches exact definition
    assert math.isclose(bench.weighted_mean([0.5, 1.0], [1.0, 3.0]), 0.875, rel_tol=1e-9)

    # Aligned deltas pairs only overlapping repeat indices
    deltas, keys = bench.aligned_deltas({0: 0.9, 1: 0.8, 2: 0.85}, {0: 0.7, 2: 0.8, 3: 0.5})
    assert keys == [0, 2]
    assert math.isclose(deltas[0], 0.2, rel_tol=1e-9)
    assert math.isclose(deltas[1], 0.05, rel_tol=1e-9)


# ---------------------------------------------------------------------------
# 5. Competitor parity matrix enforcement
# ---------------------------------------------------------------------------


def test_parity_doc_exists_covers_competitors_and_enforces_dates_or_unverified() -> None:
    assert PARITY_DOC_PATH.is_file(), f"Missing parity doc: {PARITY_DOC_PATH}"
    text = PARITY_DOC_PATH.read_text(encoding="utf-8")

    # Must name Manvi, DevCouncil, and all five commercial competitors
    for name in ["Manvi", "DevCouncil", *REQUIRED_COMPETITORS]:
        assert name in text, f"Parity doc missing reviewer: {name}"

    # Extract Markdown tables and verify every data cell in the parity matrix table
    lines = text.splitlines()
    table_blocks: list[list[str]] = []
    cur: list[str] = []
    for line in lines:
        if line.strip().startswith("|") and line.strip().endswith("|"):
            cur.append(line.strip())
        else:
            if len(cur) >= 3:
                table_blocks.append(cur)
            cur = []
    if len(cur) >= 3:
        table_blocks.append(cur)

    # Locate the main parity comparison table (contains CodeRabbit and Greptile)
    parity_tables = [
        tbl for tbl in table_blocks if any("CodeRabbit" in row for row in tbl) and any("Greptile" in row for row in tbl)
    ]
    assert parity_tables, "Could not find competitor parity Markdown table in docs/parity/pr-review.md"

    main_table = parity_tables[0]
    header_cells = [c.strip() for c in main_table[0].strip("|").split("|")]
    data_rows = main_table[2:]
    assert len(data_rows) >= 7, "Parity table must cover Manvi, DevCouncil, and all 5 competitors"

    # Required columns/dimensions must appear in header or row labels
    full_table_text = "\n".join(main_table).lower()
    for required_dim in [
        "precision",
        "recall",
        "fp/pr",
        "severity",
        "latency",
        "$/review",
        "local-model",
        "egress redaction",
        "seat pricing",
    ]:
        assert required_dim in full_table_text, f"Parity table missing required dimension: {required_dim}"

    # Every value cell (excluding the first identifier column) must either be
    # explicitly marked `unverified` OR contain a YYYY-MM-DD date and a source citation (`[S...]` or `http` or doc path).
    citation_re = re.compile(r"(\[S\d+\]|https?://|`[^`]+\.(md|py|json)`)")
    for row in data_rows:
        cells = [c.strip() for c in row.strip("|").split("|")]
        assert len(cells) == len(header_cells), f"Malformed table row: {row}"
        for col_name, cell in zip(header_cells[1:], cells[1:]):
            if "unverified" in cell.lower():
                continue
            assert ISO_DATE_RE.search(cell), (
                f"Verified parity cell missing ISO date (YYYY-MM-DD) for {cells[0]} / {col_name}: {cell!r}"
            )
            assert citation_re.search(cell), (
                f"Verified parity cell missing source citation for {cells[0]} / {col_name}: {cell!r}"
            )


# ---------------------------------------------------------------------------
# 6. End-to-end CLI execution (--repeats 3)
# ---------------------------------------------------------------------------


def test_cli_end_to_end_repeats_3_produces_records_and_summary(tmp_path: Path) -> None:
    assert HARNESS_PATH.is_file(), f"Missing harness: {HARNESS_PATH}"
    out_dir = tmp_path / "run_out"
    proc = subprocess.run(
        [
            sys.executable,
            str(HARNESS_PATH),
            "--repeats",
            "3",
            "--out",
            str(out_dir),
        ],
        capture_output=True,
        text=True,
    )
    assert proc.returncode == 0, f"CLI failed:\nSTDOUT:\n{proc.stdout}\nSTDERR:\n{proc.stderr}"

    records_path = out_dir / "records.json"
    summary_path = out_dir / "summary.json"
    assert records_path.is_file()
    assert summary_path.is_file()

    records = json.loads(records_path.read_text(encoding="utf-8"))
    summary = json.loads(summary_path.read_text(encoding="utf-8"))

    assert isinstance(records, list) and len(records) >= 15 * 3
    assert summary["repeats"] == 3
    assert "arms" in summary

    # Local arms must have full metrics with median, IQR, and bootstrap 95% CI
    for arm_name in ("manvi_work_review_pr", "devcouncil_prgate", "devcouncil_dcverify"):
        assert arm_name in summary["arms"], f"Missing arm {arm_name} in summary.json"
        arm_summary = summary["arms"][arm_name]
        assert arm_summary["usable_runs"] == 15 * 3
        metrics = arm_summary["metrics"]
        for metric_name in (
            "precision",
            "recall",
            "fp_per_pr",
            "severity_accuracy",
            "wall_clock_latency_s",
            "cost_usd_per_review",
        ):
            m = metrics[metric_name]
            for field in ("median", "iqr", "mean", "ci_95_low", "ci_95_high", "n_repeats"):
                assert field in m, f"{arm_name}.{metric_name} missing {field}"
            assert m["n_repeats"] == 3
        assert "latency_p50_s" in arm_summary
        assert "latency_p95_s" in arm_summary
        assert "latency_iqr_s" in arm_summary

    # Unrun competitor arms must be explicitly marked unverified
    for comp in ("coderabbit", "greptile", "cursor_bugbot", "github_copilot", "graphite_reviewer"):
        assert comp in summary["arms"], f"Missing competitor arm {comp} in summary.json"
        assert summary["arms"][comp]["status"] == "unverified"
