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


# ---------------------------------------------------------------------------
# 7. Real-PR v2 corpus validation (Rust, Go, TypeScript, Swift, Python)
# ---------------------------------------------------------------------------

V2_CORPUS_DIR = CORPUS_DIR / "v2"
V2_MANIFEST_PATH = V2_CORPUS_DIR / "manifest.json"
REQUIRED_LANGUAGES_V2 = {"rust", "go", "typescript", "swift", "python"}


def test_v2_corpus_manifest_validates_all_five_languages_including_swift() -> None:
    assert V2_MANIFEST_PATH.is_file(), f"Missing v2 corpus manifest: {V2_MANIFEST_PATH}"
    manifest = json.loads(V2_MANIFEST_PATH.read_text(encoding="utf-8"))
    assert manifest.get("schema_version") == 2
    assert manifest.get("corpus_version") == "2.0.0"

    bench = _import_harness()
    errors = bench.validate_corpus_manifest(manifest, corpus_dir=V2_CORPUS_DIR)
    assert errors == [], f"v2 corpus validation failed: {errors}"

    cases = manifest["cases"]
    assert len(cases) >= 15
    by_lang: dict[str, set[str]] = {lang: set() for lang in REQUIRED_LANGUAGES_V2}
    for case in cases:
        assert case["language"] in REQUIRED_LANGUAGES_V2
        by_lang[case["language"]].add(case["category"])
    for lang, cats in by_lang.items():
        assert cats == REQUIRED_CATEGORIES, f"v2 language {lang} missing categories: {REQUIRED_CATEGORIES - cats}"

    # Removing Swift clean_control must fail validation
    without_swift_clean = json.loads(json.dumps(manifest))
    without_swift_clean["cases"] = [
        c for c in without_swift_clean["cases"] if not (c["language"] == "swift" and c["category"] == "clean_control")
    ]
    missing_errors = bench.validate_corpus_manifest(without_swift_clean, corpus_dir=V2_CORPUS_DIR)
    assert any("swift" in err and "clean_control" in err for err in missing_errors), (
        f"Expected missing swift clean_control error, got: {missing_errors}"
    )


def test_v2_corpus_validation_rejects_placeholder_shas() -> None:
    bench = _import_harness()
    assert hasattr(bench, "is_placeholder_sha"), "Expected is_placeholder_sha helper in pr_review_bench"

    placeholder_shas = [
        "1a2b3c4d5e6f708192a3b4c5d6e7f8091a2b3c4d",
        "11223344556677889900aabbccddeeff11223344",
        "0123456789abcdef0123456789abcdef01234567",
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef",
    ]
    for sha in placeholder_shas:
        assert bench.is_placeholder_sha(sha), f"Expected placeholder SHA to be rejected: {sha}"

    real_shas = [
        "4cfdc2837fdaee3028d413e767c1f30e08e8f05a",
        "746ef07158728502482cea9f880a6f4b21ef29a9",
        "486d438867227ad1e41c28aa26bbf3fffa2f3fd4",
    ]
    for sha in real_shas:
        assert not bench.is_placeholder_sha(sha), f"Real SHA falsely flagged as placeholder: {sha}"

    # Mutating a v2 manifest case to a placeholder SHA must fail validation
    manifest = json.loads(V2_MANIFEST_PATH.read_text(encoding="utf-8"))
    manifest["cases"][0]["base_sha"] = "1a2b3c4d5e6f708192a3b4c5d6e7f8091a2b3c4d"
    errors = bench.validate_corpus_manifest(manifest, corpus_dir=V2_CORPUS_DIR)
    assert any("placeholder" in err.lower() for err in errors), (
        f"Expected placeholder SHA validation error, got: {errors}"
    )


# ---------------------------------------------------------------------------
# 8. Live-mode non-fallback enforcement
# ---------------------------------------------------------------------------


def test_live_mode_never_falls_back_to_regex_replay_on_missing_binaries(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    bench = _import_harness()

    def _forbid_replay(*args, **kwargs):
        raise AssertionError("_run_fixture_replay_arm must NEVER be invoked in --mode live")

    monkeypatch.setattr(bench, "_run_fixture_replay_arm", _forbid_replay)

    out_dir = tmp_path / "live_missing_bins"
    rc = bench.main(
        [
            "--corpus",
            str(V2_MANIFEST_PATH),
            "--mode",
            "live",
            "--repeats",
            "3",
            "--arms",
            "manvi_full,devcouncil_prgate,devcouncil_dcverify,lappi_pr_first_pass",
            "--manvi-bin",
            "/nonexistent/manvi-bin",
            "--devcouncil-bin",
            "/nonexistent/devcouncil-bin",
            "--dcverify-bin",
            "/nonexistent/dcverify-bin",
            "--lappi-socket",
            str(tmp_path / "missing-lappi.sock"),
            "--no-network-fetch",
            "--out",
            str(out_dir),
        ]
    )
    assert rc == 0
    summary = json.loads((out_dir / "summary.json").read_text(encoding="utf-8"))
    for arm_name in ("manvi_full", "devcouncil_prgate", "devcouncil_dcverify", "lappi_pr_first_pass"):
        arm_summary = summary["arms"][arm_name]
        assert arm_summary["status"] == "unverified"
        assert arm_summary["usable_runs"] == 0
        assert arm_summary["infra_failures"]["count"] + arm_summary["skipped_runs"]["count"] > 0


# ---------------------------------------------------------------------------
# 9. Severity adapter & strict quote/line anchoring
# ---------------------------------------------------------------------------


def test_manvi_severity_adapter_and_unanchored_rejection() -> None:
    bench = _import_harness()
    assert hasattr(bench, "adapt_manvi_severity"), "Missing adapt_manvi_severity"
    assert hasattr(bench, "adapt_manvi_findings"), "Missing adapt_manvi_findings"

    assert bench.adapt_manvi_severity("blocker") == "critical"
    assert bench.adapt_manvi_severity("major") == "high"
    assert bench.adapt_manvi_severity("major", confidence="high") == "high"
    assert bench.adapt_manvi_severity("major", confidence="medium") == "medium"
    assert bench.adapt_manvi_severity("major", confidence="low") == "medium"
    assert bench.adapt_manvi_severity("nit") == "low"

    payload = {
        "ok": True,
        "unanchored_findings": ["f-unanchored"],
        "comments": [
            {
                "path": "Sources/Logging/Handlers/StreamLogHandler.swift",
                "line": 160,
                "severity": "blocker",
                "confidence": "high",
                "category": "log_injection",
                "quote": 'stream.write("\\(event.message)\\n")',
                "body": "Unescaped control characters in log message.",
            },
            {
                "path": "Sources/Logging/Handlers/StreamLogHandler.swift",
                "line": 170,
                "severity": "major",
                "confidence": "medium",
                "quote": "",
                "body": "Missing quote must be rejected.",
            },
            {
                "path": "Sources/Logging/Handlers/StreamLogHandler.swift",
                "line": 0,
                "severity": "nit",
                "quote": "let x = 1",
                "body": "Invalid line 0 must be rejected.",
            },
        ],
    }
    adapted, rejected_reasons = bench.adapt_manvi_findings(payload)
    assert len(adapted) == 1
    assert adapted[0]["file"] == "Sources/Logging/Handlers/StreamLogHandler.swift"
    assert adapted[0]["line"] == 160
    assert adapted[0]["severity"] == "critical"
    assert adapted[0]["evidence_snippet"] == 'stream.write("\\(event.message)\\n")'
    assert len(rejected_reasons) == 2


# ---------------------------------------------------------------------------
# 10. Git-worktree materializer isolation
# ---------------------------------------------------------------------------


def test_worktree_materializer_isolates_base_head_and_injected_patches(tmp_path: Path) -> None:
    bench = _import_harness()
    assert hasattr(bench, "WorktreeMaterializer"), "Missing WorktreeMaterializer"

    repo_dir = tmp_path / "src_repo"
    repo_dir.mkdir()
    git_env = {
        "GIT_AUTHOR_NAME": "Test",
        "GIT_AUTHOR_EMAIL": "test@example.com",
        "GIT_COMMITTER_NAME": "Test",
        "GIT_COMMITTER_EMAIL": "test@example.com",
        "PATH": "/usr/bin:/bin:/usr/local/bin",
    }

    def _git(*git_args: str) -> str:
        res = subprocess.run(
            ["git", "-C", str(repo_dir), *git_args],
            capture_output=True,
            text=True,
            env=git_env,
            check=True,
        )
        return res.stdout.strip()

    _git("init", "-q")
    (repo_dir / "app.py").write_text("def add(a, b):\n    return a + b\n", encoding="utf-8")
    _git("add", "app.py")
    _git("commit", "-qm", "base")
    base_sha = _git("rev-parse", "HEAD")

    (repo_dir / "app.py").write_text("def add(a, b):\n    return a + b + 0\n", encoding="utf-8")
    _git("commit", "-qam", "head")
    head_sha = _git("rev-parse", "HEAD")

    injected_diff = tmp_path / "injected.diff"
    injected_diff.write_text(
        "diff --git a/app.py b/app.py\n"
        "--- a/app.py\n"
        "+++ b/app.py\n"
        "@@ -1,2 +1,2 @@\n"
        " def add(a, b):\n"
        "-    return a + b\n"
        "+    return a - b\n",
        encoding="utf-8",
    )

    with bench.WorktreeMaterializer(repo_cache_dir=tmp_path / "cache", allow_network_fetch=False) as mat:
        # 1) checkout_head mode
        wt1 = mat.materialize(
            case={
                "id": "test-clean",
                "repository": "local/test",
                "repo_url": str(repo_dir),
                "category": "clean_control",
                "materialization_mode": "checkout_head",
                "base_sha": base_sha,
                "head_sha": head_sha,
            },
            diff_path=None,
            local_repo_override=repo_dir,
        )
        assert wt1.worktree_dir.is_dir()
        assert wt1.base_sha == base_sha
        assert wt1.head_sha == head_sha
        assert "return a + b + 0" in (wt1.worktree_dir / "app.py").read_text(encoding="utf-8")

        # 2) apply_diff_on_base mode (injected patch becomes temporary commit on base_sha)
        wt2 = mat.materialize(
            case={
                "id": "test-injected",
                "repository": "local/test",
                "repo_url": str(repo_dir),
                "category": "injected",
                "materialization_mode": "apply_diff_on_base",
                "base_sha": base_sha,
                "head_sha": None,
            },
            diff_path=injected_diff,
            local_repo_override=repo_dir,
        )
        assert wt2.worktree_dir.is_dir()
        assert wt2.base_sha == base_sha
        assert wt2.head_sha != base_sha
        assert "return a - b" in (wt2.worktree_dir / "app.py").read_text(encoding="utf-8")
        wt1_path = wt1.worktree_dir
        wt2_path = wt2.worktree_dir

    # Source repo must remain untouched and temp worktrees must be cleaned up
    assert _git("rev-parse", "HEAD") == head_sha
    assert _git("status", "--porcelain") == ""
    assert not wt1_path.exists()
    assert not wt2_path.exists()


# ---------------------------------------------------------------------------
# 11. Ablation metrics: escalation rate, miss rate, and paired lift deltas
# ---------------------------------------------------------------------------


def test_ablation_metrics_escalation_miss_rate_and_paired_lifts() -> None:
    bench = _import_harness()
    assert hasattr(bench, "compute_ablation_lifts"), "Missing compute_ablation_lifts"

    records = []
    for rep in range(3):
        # manvi_full: recall=1.0, precision=1.0, cost=0.10
        records.append(
            {
                "arm": "manvi_full",
                "execution_mode": "live",
                "case_id": "c1",
                "rep": rep,
                "status": "ok",
                "stop_reason": "ok",
                "errors": [],
                "tokens_used": 1000,
                "tp": 2,
                "fp": 0,
                "fn": 0,
                "gt_defects_count": 2,
                "severity_matches": 2,
                "rejected_findings": 0,
                "wall_clock_latency_s": 2.0 + 0.1 * rep,
                "cost_usd": 0.10,
            }
        )
        # manvi_no_devmap: recall=0.5, precision=1.0, cost=0.09
        records.append(
            {
                "arm": "manvi_no_devmap",
                "execution_mode": "live",
                "case_id": "c1",
                "rep": rep,
                "status": "ok",
                "stop_reason": "ok",
                "errors": [],
                "tokens_used": 900,
                "tp": 1,
                "fp": 0,
                "fn": 1,
                "gt_defects_count": 2,
                "severity_matches": 1,
                "rejected_findings": 0,
                "wall_clock_latency_s": 1.8 + 0.1 * rep,
                "cost_usd": 0.09,
            }
        )
        # manvi_no_devcouncil: recall=0.5, precision=0.5, cost=0.10
        records.append(
            {
                "arm": "manvi_no_devcouncil",
                "execution_mode": "live",
                "case_id": "c1",
                "rep": rep,
                "status": "ok",
                "stop_reason": "ok",
                "errors": [],
                "tokens_used": 950,
                "tp": 1,
                "fp": 1,
                "fn": 1,
                "gt_defects_count": 2,
                "severity_matches": 1,
                "rejected_findings": 0,
                "wall_clock_latency_s": 1.7 + 0.1 * rep,
                "cost_usd": 0.10,
            }
        )
        # lappi_pr_plus_manvi_full: 2 PRs per rep:
        # c1 (2 gt defects) escalated -> caught 2
        # c2 (1 gt defect) NOT escalated -> missed 1 defect (first_pass_miss_rate = 1/3)
        # c3 (0 gt defects) NOT escalated -> clean pass
        # -> escalation_rate = 1/3, miss_rate = 1/3
        records.extend(
            [
                {
                    "arm": "lappi_pr_plus_manvi_full",
                    "execution_mode": "live",
                    "case_id": "c1",
                    "rep": rep,
                    "status": "ok",
                    "stop_reason": "ok",
                    "errors": [],
                    "tokens_used": 1000,
                    "tp": 2,
                    "fp": 0,
                    "fn": 0,
                    "gt_defects_count": 2,
                    "first_pass_escalated": True,
                    "first_pass_missed_defects": 0,
                    "severity_matches": 2,
                    "rejected_findings": 0,
                    "wall_clock_latency_s": 2.1,
                    "cost_usd": 0.10,
                },
                {
                    "arm": "lappi_pr_plus_manvi_full",
                    "execution_mode": "live",
                    "case_id": "c2",
                    "rep": rep,
                    "status": "ok",
                    "stop_reason": "ok",
                    "errors": [],
                    "tokens_used": 50,
                    "tp": 0,
                    "fp": 0,
                    "fn": 1,
                    "gt_defects_count": 1,
                    "first_pass_escalated": False,
                    "first_pass_missed_defects": 1,
                    "severity_matches": 0,
                    "rejected_findings": 0,
                    "wall_clock_latency_s": 0.05,
                    "cost_usd": 0.0,
                },
                {
                    "arm": "lappi_pr_plus_manvi_full",
                    "execution_mode": "live",
                    "case_id": "c3",
                    "rep": rep,
                    "status": "ok",
                    "stop_reason": "ok",
                    "errors": [],
                    "tokens_used": 50,
                    "tp": 0,
                    "fp": 0,
                    "fn": 0,
                    "gt_defects_count": 0,
                    "first_pass_escalated": False,
                    "first_pass_missed_defects": 0,
                    "severity_matches": 0,
                    "rejected_findings": 0,
                    "wall_clock_latency_s": 0.05,
                    "cost_usd": 0.0,
                },
            ]
        )

    summaries = {
        arm: bench.summarize_arm(arm, records, repeats=3, rng_seed=0, n_boot=500)
        for arm in ("manvi_full", "manvi_no_devmap", "manvi_no_devcouncil", "lappi_pr_plus_manvi_full")
    }
    lappi_metrics = summaries["lappi_pr_plus_manvi_full"]["metrics"]
    assert "first_pass_escalation_rate" in lappi_metrics
    assert "first_pass_miss_rate" in lappi_metrics
    assert math.isclose(lappi_metrics["first_pass_escalation_rate"]["median"], 1.0 / 3.0, rel_tol=1e-5)
    assert math.isclose(lappi_metrics["first_pass_miss_rate"]["median"], 1.0 / 3.0, rel_tol=1e-5)

    lifts = bench.compute_ablation_lifts(summaries, n_boot=500, rng_seed=0)
    assert "devmap" in lifts
    assert "devcouncil" in lifts
    assert "lappi_pr" in lifts
    assert math.isclose(lifts["devmap"]["recall"]["median"], 0.5, rel_tol=1e-5)
    assert math.isclose(lifts["devcouncil"]["precision"]["median"], 0.5, rel_tol=1e-5)
    assert lifts["lappi_pr"]["cost_usd_per_review"]["median"] < 0.0


# ---------------------------------------------------------------------------
# 12. Parity doc committed v2 artifact reference check
# ---------------------------------------------------------------------------


def test_parity_doc_references_committed_v2_result_paths() -> None:
    text = PARITY_DOC_PATH.read_text(encoding="utf-8")
    expected_rel = "benchmarks/results/pr-review-v2-latest/summary.json"
    assert expected_rel in text, f"docs/parity/pr-review.md must reference committed artifact {expected_rel}"
    artifact_path = REPO_ROOT / expected_rel
    assert artifact_path.is_file(), f"Referenced committed artifact does not exist: {artifact_path}"
    payload = json.loads(artifact_path.read_text(encoding="utf-8"))
    assert payload.get("corpus_version") == "2.0.0"
    assert payload.get("execution_mode") == "live"
    assert payload.get("repeats", 0) >= 3
    for comp in ("coderabbit", "greptile", "cursor_bugbot", "github_copilot", "graphite_reviewer"):
        assert payload["arms"][comp]["status"] == "unverified"


# ---------------------------------------------------------------------------
# 13. End-to-end live CLI with local binaries + Lappi-PR Unix socket
# ---------------------------------------------------------------------------


def test_live_cli_end_to_end_produces_all_metrics_and_ablation_lifts(tmp_path: Path) -> None:
    import os
    import socket
    import stat
    import threading

    # Build a small local git repo with 5 language files so all 15 cases materialize cleanly
    repo_dir = tmp_path / "repo"
    repo_dir.mkdir()
    git_env = {
        "GIT_AUTHOR_NAME": "Test",
        "GIT_AUTHOR_EMAIL": "test@example.com",
        "GIT_COMMITTER_NAME": "Test",
        "GIT_COMMITTER_EMAIL": "test@example.com",
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
    }

    def _git(*args: str) -> str:
        return subprocess.check_output(
            ["git", "-C", str(repo_dir), *args], text=True, env=git_env
        ).strip()

    _git("init", "-q")
    lang_files = {
        "rust": ("src/lib.rs", "pub fn f() -> i32 { 1 }\n", "pub fn f() -> i32 { 2 }\n", "pub fn f() -> i32 { /* BUG_MARKER */ 9 }\n"),
        "go": ("main.go", "package main\nfunc f() int { return 1 }\n", "package main\nfunc f() int { return 2 }\n", "package main\nfunc f() int { /* BUG_MARKER */ return 9 }\n"),
        "typescript": ("index.ts", "export const f = () => 1;\n", "export const f = () => 2;\n", "export const f = () => /* BUG_MARKER */ 9;\n"),
        "swift": ("Sources/App.swift", "public func f() -> Int { return 1 }\n", "public func f() -> Int { return 2 }\n", "public func f() -> Int { /* BUG_MARKER */ return 9 }\n"),
        "python": ("app.py", "def f():\n    return 1\n", "def f():\n    return 2\n", "def f():\n    return 9  # BUG_MARKER\n"),
    }
    for fpath, base_txt, _, _ in lang_files.values():
        p = repo_dir / fpath
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text(base_txt, encoding="utf-8")
    _git("add", "-A")
    _git("commit", "-qm", "base")
    base_sha = _git("rev-parse", "HEAD")

    for fpath, _, head_txt, _ in lang_files.values():
        (repo_dir / fpath).write_text(head_txt, encoding="utf-8")
    _git("commit", "-qam", "clean head")
    head_sha = _git("rev-parse", "HEAD")

    # Build a valid v2 corpus manifest pointing at the local git repo cache
    corpus_dir = tmp_path / "v2_corpus"
    fixtures_dir = corpus_dir / "fixtures"
    fixtures_dir.mkdir(parents=True)
    cache_dir = tmp_path / "cache"
    cache_dir.mkdir()
    (cache_dir / "local__demo").symlink_to(repo_dir)

    cases = []
    for lang, (fpath, base_txt, head_txt, bug_txt) in lang_files.items():
        # clean_control
        clean_diff = subprocess.check_output(
            ["git", "-C", str(repo_dir), "diff", base_sha, head_sha, "--", fpath], text=True, env=git_env
        )
        (fixtures_dir / f"{lang}-clean.diff").write_text(clean_diff, encoding="utf-8")
        cases.append({
            "id": f"{lang}-clean",
            "language": lang,
            "category": "clean_control",
            "repository": "local/demo",
            "repo_url": "https://github.com/local/demo",
            "source_url": f"https://github.com/local/demo/commit/{head_sha}",
            "is_public_oss": True,
            "base_sha": base_sha,
            "head_sha": head_sha,
            "base_commit_date": "2026-12-18",
            "materialization_mode": "checkout_head",
            "diff_fixture": f"fixtures/{lang}-clean.diff",
            "ground_truth_defects": [],
        })
        # historical + injected diffs generated on base_sha
        for cat in ("historical", "injected"):
            (repo_dir / fpath).write_text(base_txt, encoding="utf-8")
            _git("checkout", "-q", base_sha, "--", fpath)
            (repo_dir / fpath).write_text(bug_txt, encoding="utf-8")
            bug_diff = subprocess.check_output(
                ["git", "-C", str(repo_dir), "diff", base_sha, "--", fpath], text=True, env=git_env
            )
            _git("checkout", "-q", head_sha, "--", fpath)
            (fixtures_dir / f"{lang}-{cat}.diff").write_text(bug_diff, encoding="utf-8")
            cases.append({
                "id": f"{lang}-{cat}",
                "language": lang,
                "category": cat,
                "repository": "local/demo",
                "repo_url": "https://github.com/local/demo",
                "source_url": f"https://github.com/local/demo/commit/{base_sha}",
                "is_public_oss": True,
                "base_sha": base_sha,
                "head_sha": head_sha if cat == "historical" else None,
                "base_commit_date": "2026-12-18",
                "materialization_mode": "apply_diff_on_base",
                "diff_fixture": f"fixtures/{lang}-{cat}.diff",
                "ground_truth_defects": [{
                    "id": f"{lang}-{cat}-d1",
                    "file": fpath,
                    "start_line": 1,
                    "end_line": 2,
                    "citation": f"{fpath}:1-2",
                    "bug_class": "logic_bug",
                    "severity": "critical",
                    "evidence_rationale": "Test defect on changed line.",
                }],
            })

    manifest_path = corpus_dir / "manifest.json"
    manifest_path.write_text(
        json.dumps({"schema_version": 2, "corpus_version": "2.0.0", "cases": cases}, indent=2),
        encoding="utf-8",
    )

    # Create executable local stub binaries for manvi, devcouncil, dcverify
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()

    manvi_stub = bin_dir / "manvi"
    manvi_stub.write_text(
        f"#!{sys.executable}\n"
        "import json, subprocess, sys\n"
        "args = sys.argv[1:]\n"
        "no_devmap = '--no-devmap' in args\n"
        "no_dc = '--no-devcouncil' in args\n"
        "co = args[args.index('--checkout') + 1]\n"
        "base = args[args.index('--base') + 1]\n"
        "head = args[args.index('--head') + 1]\n"
        "diff = subprocess.check_output(['git', '-C', co, 'diff', base, head], text=True)\n"
        "files = [l[6:].strip() for l in diff.splitlines() if l.startswith('+++ b/')]\n"
        "is_bug = 'BUG_MARKER' in diff\n"
        "comments = []\n"
        "if is_bug and not (no_devmap and no_dc) and files:\n"
        "    comments.append({'path': files[0], 'line': 1, 'severity': 'blocker', 'confidence': 'high', 'category': 'logic_bug', 'quote': 'BUG_MARKER', 'body': 'bug'})\n"
        "if no_dc and not is_bug and files:\n"
        "    comments.append({'path': files[0], 'line': 1, 'severity': 'nit', 'confidence': 'low', 'category': 'noise', 'quote': 'return 2', 'body': 'fp'})\n"
        "cost = 50_000_000 if not no_devmap else 40_000_000\n"
        "print(json.dumps({'ok': True, 'comments': comments, 'budget': {'input_tokens': 100, 'output_tokens': 50, 'review_nano_usd': cost}}))\n"
        "sys.exit(10 if comments else 0)\n",
        encoding="utf-8",
    )
    manvi_stub.chmod(manvi_stub.stat().st_mode | stat.S_IXUSR)

    dc_stub = bin_dir / "devcouncil"
    dc_stub.write_text(
        f"#!{sys.executable}\n"
        "import json, sys\n"
        "print(json.dumps({'schema': 'devcouncil.pr_gate/v1', 'outcome': 'success', 'findings': []}))\n",
        encoding="utf-8",
    )
    dc_stub.chmod(dc_stub.stat().st_mode | stat.S_IXUSR)

    dcv_stub = bin_dir / "dcverify"
    dcv_stub.write_text(
        f"#!{sys.executable}\n"
        "import json, sys\n"
        "_ = sys.stdin.read()\n"
        "print(json.dumps({'ok': True, 'findings': []}))\n",
        encoding="utf-8",
    )
    dcv_stub.chmod(dcv_stub.stat().st_mode | stat.S_IXUSR)

    # Start a real Unix-socket Lappi-PR contract server in a background thread
    sock_path = str(tmp_path / "lappi.sock")
    srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    srv.bind(sock_path)
    srv.listen(16)
    srv.settimeout(0.2)
    stop_evt = threading.Event()

    def _serve_lappi() -> None:
        import base64
        while not stop_evt.is_set():
            try:
                conn, _ = srv.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            with conn:
                raw = b""
                while b"\n" not in raw:
                    chunk = conn.recv(65536)
                    if not chunk:
                        break
                    raw += chunk
                if not raw:
                    continue
                req = json.loads(raw.decode("utf-8"))
                ctx_txt = base64.b64decode(req["context_b64"]).decode("utf-8", errors="replace")
                pred = "logic" if "BUG_MARKER" in ctx_txt else "clean"
                reply = {
                    "status": "ok",
                    "backend": "stub",
                    "slots": {
                        "defect_class": {"value": pred, "conformal_set": [pred], "score": 0.9, "noul": False, "degraded": False},
                        "defect_span": {"value": {"start_line": 1, "end_line": 2} if pred != "clean" else None, "conformal_set": [], "score": 0.9, "noul": pred == "clean", "degraded": False},
                    },
                }
                conn.sendall((json.dumps(reply) + "\n").encode("utf-8"))

    t = threading.Thread(target=_serve_lappi, daemon=True)
    t.start()
    try:
        out_dir = tmp_path / "live_e2e_out"
        proc = subprocess.run(
            [
                sys.executable,
                str(HARNESS_PATH),
                "--corpus",
                str(manifest_path),
                "--mode",
                "live",
                "--repeats",
                "3",
                "--n-boot",
                "200",
                "--repo-cache-dir",
                str(cache_dir),
                "--no-network-fetch",
                "--manvi-bin",
                str(manvi_stub),
                "--devcouncil-bin",
                str(dc_stub),
                "--dcverify-bin",
                str(dcv_stub),
                "--lappi-socket",
                sock_path,
                "--out",
                str(out_dir),
            ],
            capture_output=True,
            text=True,
        )
        assert proc.returncode == 0, f"Live CLI failed:\nSTDOUT:\n{proc.stdout}\nSTDERR:\n{proc.stderr}"
    finally:
        stop_evt.set()
        srv.close()
        t.join(timeout=2.0)

    summary = json.loads((out_dir / "summary.json").read_text(encoding="utf-8"))
    assert summary["execution_mode"] == "live"
    assert summary["repeats"] == 3
    for arm_name in (
        "manvi_full",
        "manvi_no_devmap",
        "manvi_no_devcouncil",
        "manvi_bare_llm",
        "lappi_pr_first_pass",
        "lappi_pr_plus_manvi_full",
        "devcouncil_prgate",
        "devcouncil_dcverify",
    ):
        assert summary["arms"][arm_name]["status"] == "verified", f"{arm_name} not verified"
        assert summary["arms"][arm_name]["usable_runs"] == 15 * 3

    lappi_m = summary["arms"]["lappi_pr_plus_manvi_full"]["metrics"]
    assert "first_pass_escalation_rate" in lappi_m
    assert "first_pass_miss_rate" in lappi_m
    assert math.isclose(lappi_m["first_pass_escalation_rate"]["median"], 10.0 / 15.0, rel_tol=1e-5)
    assert math.isclose(lappi_m["first_pass_miss_rate"]["median"], 0.0, rel_tol=1e-5)

    lifts = summary["ablation_lifts"]
    for lift_key in ("devmap", "devcouncil", "devmap_plus_devcouncil", "lappi_pr"):
        assert lift_key in lifts, f"Missing ablation lift {lift_key}"
    # DevCouncil suppressed noise FPs on clean controls -> positive precision lift
    assert lifts["devcouncil"]["precision"]["median"] > 0.0
    # Full stack beats bare LLM on recall
    assert lifts["devmap_plus_devcouncil"]["recall"]["median"] > 0.0
    # Lappi-PR saves cost by skipping clean controls
    assert lifts["lappi_pr"]["cost_usd_per_review"]["median"] < 0.0


