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
# 7. v2 hermetic git-bundle corpus, SHA-256 verification & 5-language coverage
# ---------------------------------------------------------------------------

V2_CORPUS_DIR = CORPUS_DIR / "v2"
V2_MANIFEST_PATH = V2_CORPUS_DIR / "manifest.json"
V3_CORPUS_DIR = CORPUS_DIR / "v3"
V3_MANIFEST_PATH = V3_CORPUS_DIR / "manifest.json"
PACKAGER_PATH = BENCH_DIR / "package_pr_corpus.py"
V2_REQUIRED_LANGUAGES = {"rust", "go", "typescript", "swift", "python"}
SHA256_RE = re.compile(r"^[0-9a-f]{64}$")


def test_v2_corpus_manifest_exists_covers_five_languages_including_swift_and_verifies_bundles() -> None:
    assert V2_MANIFEST_PATH.is_file(), f"Missing v2 corpus manifest: {V2_MANIFEST_PATH}"
    manifest = json.loads(V2_MANIFEST_PATH.read_text(encoding="utf-8"))
    assert manifest.get("schema_version") == 2
    assert isinstance(manifest.get("corpus_version"), str) and manifest["corpus_version"].startswith("2.")
    cases = manifest.get("cases")
    assert isinstance(cases, list) and len(cases) >= 15

    bench = _import_harness()
    errors = bench.validate_corpus_manifest(manifest, corpus_dir=V2_CORPUS_DIR)
    assert errors == [], f"v2 corpus validation failed: {errors}"

    by_lang: dict[str, set[str]] = {lang: set() for lang in V2_REQUIRED_LANGUAGES}
    for case in cases:
        cid = case["id"]
        lang = case["language"]
        cat = case["category"]
        assert lang in V2_REQUIRED_LANGUAGES, f"{cid}: unexpected v2 language {lang!r}"
        assert cat in REQUIRED_CATEGORIES
        by_lang[lang].add(cat)
        assert case.get("is_public_oss") is True
        assert SHA40_RE.match(case["base_sha"])
        assert SHA40_RE.match(case["head_sha"])
        assert case["base_sha"] != case["head_sha"]
        assert SHA256_RE.match(case["bundle_sha256"]), f"{cid}: invalid bundle_sha256"
        bundle_path = V2_CORPUS_DIR / case["bundle_path"]
        assert bundle_path.is_file(), f"{cid}: missing bundle {bundle_path}"
        ok, reason = bench.verify_bundle_sha256(bundle_path, case["bundle_sha256"])
        assert ok, f"{cid}: bundle SHA-256 verification failed: {reason}"

    for lang, cats in by_lang.items():
        assert cats == REQUIRED_CATEGORIES, f"v2 language {lang} missing categories: {REQUIRED_CATEGORIES - cats}"


def test_bundle_checksum_mismatch_and_missing_bundle_are_explicit_infra_failures(tmp_path: Path) -> None:
    bench = _import_harness()
    bundle_file = tmp_path / "sample.bundle"
    bundle_file.write_bytes(b"fake bundle bytes")

    ok, reason = bench.verify_bundle_sha256(bundle_file, "0" * 64)
    assert not ok
    assert reason == "checksum_mismatch"

    ok_missing, reason_missing = bench.verify_bundle_sha256(tmp_path / "does_not_exist.bundle", "0" * 64)
    assert not ok_missing
    assert reason_missing == "missing_bundle"


def test_offline_worktree_extraction_from_v2_bundle(tmp_path: Path) -> None:
    bench = _import_harness()
    manifest = json.loads(V2_MANIFEST_PATH.read_text(encoding="utf-8"))
    case = manifest["cases"][0]
    bundle_path = V2_CORPUS_DIR / case["bundle_path"]

    worktree_dir, diff_text = bench.unpack_bundle_worktree(
        bundle_path=bundle_path,
        base_sha=case["base_sha"],
        head_sha=case["head_sha"],
        tmp_root=tmp_path,
    )
    assert worktree_dir.is_dir()
    assert diff_text.strip(), "Expected non-empty git diff from unpacked bundle worktree"

    head_check = subprocess.run(
        ["git", "-C", str(worktree_dir), "rev-parse", "HEAD"],
        capture_output=True,
        text=True,
        check=True,
    )
    assert head_check.stdout.strip() == case["head_sha"]


def test_corpus_packaging_tool_creates_verified_shallow_bundle(tmp_path: Path) -> None:
    assert PACKAGER_PATH.is_file(), f"Missing corpus packaging tool: {PACKAGER_PATH}"
    src_repo = tmp_path / "src_repo"
    src_repo.mkdir()
    git_env = {
        "GIT_AUTHOR_NAME": "Bench Packager",
        "GIT_AUTHOR_EMAIL": "bench@example.com",
        "GIT_COMMITTER_NAME": "Bench Packager",
        "GIT_COMMITTER_EMAIL": "bench@example.com",
        "PATH": subprocess.os.environ.get("PATH", ""),
    }
    subprocess.run(["git", "-C", str(src_repo), "init", "-q"], check=True, env=git_env)
    (src_repo / "app.swift").write_text("func greet() -> String { return \"hi\" }\n", encoding="utf-8")
    subprocess.run(["git", "-C", str(src_repo), "add", "app.swift"], check=True, env=git_env)
    subprocess.run(["git", "-C", str(src_repo), "commit", "-qm", "base"], check=True, env=git_env)
    base_sha = subprocess.run(
        ["git", "-C", str(src_repo), "rev-parse", "HEAD"], capture_output=True, text=True, check=True
    ).stdout.strip()

    (src_repo / "app.swift").write_text("func greet(_ s: String?) -> String { return s! }\n", encoding="utf-8")
    subprocess.run(["git", "-C", str(src_repo), "commit", "-qam", "head"], check=True, env=git_env)
    head_sha = subprocess.run(
        ["git", "-C", str(src_repo), "rev-parse", "HEAD"], capture_output=True, text=True, check=True
    ).stdout.strip()

    out_bundle = tmp_path / "out.bundle"
    proc = subprocess.run(
        [
            sys.executable,
            str(PACKAGER_PATH),
            "bundle",
            "--source-repo",
            str(src_repo),
            "--base",
            base_sha,
            "--head",
            head_sha,
            "--out",
            str(out_bundle),
        ],
        capture_output=True,
        text=True,
    )
    assert proc.returncode == 0, f"Packager failed:\nSTDOUT:\n{proc.stdout}\nSTDERR:\n{proc.stderr}"
    meta = json.loads(proc.stdout)
    assert out_bundle.is_file()
    assert SHA256_RE.match(meta["bundle_sha256"])
    assert SHA40_RE.match(meta["base_sha"])
    assert SHA40_RE.match(meta["head_sha"])
    assert meta["base_sha"] != meta["head_sha"]

    bench = _import_harness()
    ok, _ = bench.verify_bundle_sha256(out_bundle, meta["bundle_sha256"])
    assert ok


# ---------------------------------------------------------------------------
# 7b. v3 real-OSS corpus provenance, multi-file tree & anti-leak gates
# ---------------------------------------------------------------------------


def _import_packager():
    if str(BENCH_DIR) not in sys.path:
        sys.path.insert(0, str(BENCH_DIR))
    import package_pr_corpus  # type: ignore[import-not-found]

    return package_pr_corpus


def _build_synthetic_v3_case(
    tmp_path: Path,
    *,
    author_name: str = "Real Contributor",
    author_email: str = "real.contrib@example.org",
    file_count: int = 12,
    head_code: str = "pub fn parse_id(raw: &str) -> u64 { raw.parse().unwrap() }\n",
    defect_rationale: str = "Panics on malformed numeric input via unwrap.",
    bug_class: str = "panic_on_untrusted_input",
) -> tuple[dict, Path]:
    """Create a minimal single-case v3 bundle + manifest dict for negative gate testing."""
    pkg = _import_packager()
    src_repo = tmp_path / "repo"
    src_repo.mkdir(parents=True)
    git_env = {
        "GIT_AUTHOR_NAME": author_name,
        "GIT_AUTHOR_EMAIL": author_email,
        "GIT_COMMITTER_NAME": author_name,
        "GIT_COMMITTER_EMAIL": author_email,
        "PATH": subprocess.os.environ.get("PATH", ""),
    }
    subprocess.run(["git", "-C", str(src_repo), "init", "-q"], check=True, env=git_env)
    (src_repo / "src").mkdir()
    (src_repo / "src" / "lib.rs").write_text("pub fn parse_id(raw: &str) -> Option<u64> { raw.parse().ok() }\n", encoding="utf-8")
    for idx in range(1, file_count):
        (src_repo / f"file_{idx:02d}.rs").write_text(f"pub const VAL_{idx}: usize = {idx};\n", encoding="utf-8")
    subprocess.run(["git", "-C", str(src_repo), "add", "-A"], check=True, env=git_env)
    subprocess.run(["git", "-C", str(src_repo), "commit", "-qm", "base"], check=True, env=git_env)
    base_sha = subprocess.run(
        ["git", "-C", str(src_repo), "rev-parse", "HEAD"], capture_output=True, text=True, check=True
    ).stdout.strip()

    (src_repo / "src" / "lib.rs").write_text(head_code, encoding="utf-8")
    subprocess.run(["git", "-C", str(src_repo), "commit", "-qam", "head"], check=True, env=git_env)
    head_sha = subprocess.run(
        ["git", "-C", str(src_repo), "rev-parse", "HEAD"], capture_output=True, text=True, check=True
    ).stdout.strip()

    corpus_dir = tmp_path / "corpus"
    bundle_rel = "bundles/test-case.bundle"
    bundle_abs = corpus_dir / bundle_rel
    meta = pkg.package_from_source_repo(
        source_repo=str(src_repo),
        base_ref=base_sha,
        head_ref=head_sha,
        out_bundle=bundle_abs,
        forbid_snapshot=True,
    )
    case = {
        "id": "rust-test-v3-01",
        "language": "rust",
        "category": "injected",
        "repository": "example/real-oss",
        "repo_url": "https://github.com/example/real-oss",
        "license": "MIT",
        "is_public_oss": True,
        "bundle_path": bundle_rel,
        "bundle_sha256": meta["bundle_sha256"],
        "bundle_size_bytes": meta["size_bytes"],
        "base_ref": "refs/bench/base",
        "head_ref": "refs/bench/head",
        "base_sha": meta["base_sha"],
        "head_sha": meta["head_sha"],
        "title": "test case",
        "description": "test case",
        "ground_truth_defects": [
            {
                "id": "d1",
                "file": "src/lib.rs",
                "start_line": 1,
                "end_line": 1,
                "citation": "src/lib.rs:1-1",
                "bug_class": bug_class,
                "severity": "high",
                "evidence_rationale": defect_rationale,
            }
        ],
    }
    manifest = {
        "schema_version": 3,
        "corpus_version": "3.0.0-test",
        "cases": [case],
    }
    return manifest, corpus_dir


def test_v3_corpus_manifest_exists_covers_five_languages_and_passes_anti_leak_gates() -> None:
    assert V3_MANIFEST_PATH.is_file(), f"Missing v3 corpus manifest: {V3_MANIFEST_PATH}"
    manifest = json.loads(V3_MANIFEST_PATH.read_text(encoding="utf-8"))
    assert manifest.get("schema_version") == 3
    assert isinstance(manifest.get("corpus_version"), str) and manifest["corpus_version"].startswith("3.")
    cases = manifest.get("cases")
    assert isinstance(cases, list) and len(cases) >= 15

    bench = _import_harness()
    errors = bench.validate_corpus_manifest(manifest, corpus_dir=V3_CORPUS_DIR)
    assert errors == [], f"v3 corpus validation failed: {errors}"

    by_lang: dict[str, set[str]] = {lang: set() for lang in V2_REQUIRED_LANGUAGES}
    for case in cases:
        cid = case["id"]
        lang = case["language"]
        cat = case["category"]
        assert lang in V2_REQUIRED_LANGUAGES, f"{cid}: unexpected v3 language {lang!r}"
        assert cat in REQUIRED_CATEGORIES
        by_lang[lang].add(cat)
        assert case.get("is_public_oss") is True
        assert case.get("license"), f"{cid}: missing license"
        assert SHA40_RE.match(case["base_sha"])
        assert SHA40_RE.match(case["head_sha"])
        assert case["base_sha"] != case["head_sha"]
        assert SHA256_RE.match(case["bundle_sha256"]), f"{cid}: invalid bundle_sha256"
        bundle_path = V3_CORPUS_DIR / case["bundle_path"]
        assert bundle_path.is_file(), f"{cid}: missing bundle {bundle_path}"
        assert bundle_path.stat().st_size <= 2 * 1024 * 1024, f"{cid}: bundle exceeds 2 MiB guard"
        ok, reason = bench.verify_bundle_sha256(bundle_path, case["bundle_sha256"])
        assert ok, f"{cid}: bundle SHA-256 verification failed: {reason}"

    for lang, cats in by_lang.items():
        assert cats == REQUIRED_CATEGORIES, f"v3 language {lang} missing categories: {REQUIRED_CATEGORIES - cats}"


def test_offline_worktree_extraction_from_v3_bundle(tmp_path: Path) -> None:
    bench = _import_harness()
    manifest = json.loads(V3_MANIFEST_PATH.read_text(encoding="utf-8"))
    case = manifest["cases"][0]
    bundle_path = V3_CORPUS_DIR / case["bundle_path"]

    worktree_dir, diff_text = bench.unpack_bundle_worktree(
        bundle_path=bundle_path,
        base_sha=case["base_sha"],
        head_sha=case["head_sha"],
        tmp_root=tmp_path,
    )
    assert worktree_dir.is_dir()
    assert diff_text.strip(), "Expected non-empty git diff from unpacked v3 bundle worktree"

    head_check = subprocess.run(
        ["git", "-C", str(worktree_dir), "rev-parse", "HEAD"],
        capture_output=True,
        text=True,
        check=True,
    )
    assert head_check.stdout.strip() == case["head_sha"]

    ls_files = subprocess.run(
        ["git", "-C", str(worktree_dir), "ls-files"],
        capture_output=True,
        text=True,
        check=True,
    ).stdout.splitlines()
    assert len(ls_files) >= bench.MIN_V3_REPO_FILES


def test_v3_validator_rejects_synthetic_packager_author_tiny_tree_and_leaked_comments(tmp_path: Path) -> None:
    bench = _import_harness()

    # 1. Synthetic packager author must be rejected
    manifest_author, dir_author = _build_synthetic_v3_case(
        tmp_path / "bad_author",
        author_name="DevCouncil Corpus Packager",
        author_email="corpus-packager@devcouncil.local",
    )
    errs_author = bench.validate_corpus_manifest(manifest_author, corpus_dir=dir_author)
    assert any("synthetic packager" in e for e in errs_author), f"Expected packager author error, got: {errs_author}"

    # 2. Synthetic 2-file tree must be rejected
    manifest_small, dir_small = _build_synthetic_v3_case(
        tmp_path / "tiny_tree",
        file_count=2,
    )
    errs_small = bench.validate_corpus_manifest(manifest_small, corpus_dir=dir_small)
    assert any("tracked file" in e for e in errs_small), f"Expected minimum file count error, got: {errs_small}"

    # 3. Added BUG token must be rejected
    manifest_bug, dir_bug = _build_synthetic_v3_case(
        tmp_path / "leaked_bug",
        head_code="// BUG: unchecked unwrap here\npub fn parse_id(raw: &str) -> u64 { raw.parse().unwrap() }\n",
    )
    errs_bug = bench.validate_corpus_manifest(manifest_bug, corpus_dir=dir_bug)
    assert any("BUG" in e for e in errs_bug), f"Expected BUG leak error, got: {errs_bug}"

    # 4. Leaked defect explanation matching ground_truth_defects must be rejected even without BUG token
    manifest_rat, dir_rat = _build_synthetic_v3_case(
        tmp_path / "leaked_rationale",
        head_code=(
            "// Untrusted peer frame input parsed with unwrap()\n"
            "pub fn parse_id(raw: &str) -> u64 { raw.parse().unwrap() }\n"
        ),
        defect_rationale="Calls raw.parse().unwrap() on external peer input frames, crashing worker.",
    )
    errs_rat = bench.validate_corpus_manifest(manifest_rat, corpus_dir=dir_rat)
    assert any("leaked ground_truth" in e for e in errs_rat), f"Expected rationale leak error, got: {errs_rat}"

    # 5. Leaked 'injected defect' marker must be rejected
    manifest_inj, dir_inj = _build_synthetic_v3_case(
        tmp_path / "leaked_injected",
        head_code="// injected defect for testing\npub fn parse_id(raw: &str) -> u64 { raw.parse().unwrap() }\n",
    )
    errs_inj = bench.validate_corpus_manifest(manifest_inj, corpus_dir=dir_inj)
    assert any("leaked defect comment marker" in e for e in errs_inj), f"Expected marker leak error, got: {errs_inj}"


def test_build_manifest_from_spec_cannot_claim_public_oss(tmp_path: Path) -> None:
    pkg = _import_packager()
    spec_path = tmp_path / "spec.json"
    spec_data = {
        "corpus_version": "2.0.0-synthetic",
        "cases": [
            {
                "id": "synth-01",
                "language": "rust",
                "category": "clean_control",
                "repository": "example/synth",
                "repo_url": "https://github.com/example/synth",
                "license": "MIT",
                "title": "synthetic",
                "description": "synthetic",
                "base_files": {"a.rs": "fn a() {}\n"},
                "head_files": {"a.rs": "fn a() { let _ = 1; }\n"},
                "ground_truth_defects": [],
            }
        ],
    }
    spec_path.write_text(json.dumps(spec_data), encoding="utf-8")
    out_manifest = pkg.build_manifest_from_spec(spec_path, tmp_path / "out_false")
    built = json.loads(out_manifest.read_text(encoding="utf-8"))
    assert built["cases"][0]["is_public_oss"] is False

    spec_data["cases"][0]["is_public_oss"] = True
    spec_path.write_text(json.dumps(spec_data), encoding="utf-8")
    with pytest.raises(ValueError, match="is_public_oss"):
        pkg.build_manifest_from_spec(spec_path, tmp_path / "out_true")


# ---------------------------------------------------------------------------
# 8. Deterministic severity mapping & strict unanchored finding rejection
# ---------------------------------------------------------------------------


def test_manvi_severity_mapping_is_deterministic_and_rejects_unanchored_findings() -> None:
    bench = _import_harness()

    assert bench.map_manvi_severity("blocker") == "critical"
    assert bench.map_manvi_severity("major") == "high"
    assert bench.map_manvi_severity("major", confidence="low") == "medium"
    assert bench.map_manvi_severity("major", category="maintainability") == "medium"
    assert bench.map_manvi_severity("nit") == "low"
    assert bench.map_manvi_severity("critical") == "critical"
    assert bench.map_manvi_severity("unknown_sev") is None

    manvi_payload = {
        "ok": True,
        "unanchored_findings": ["f-unanchored"],
        "review_record": {
            "findings": [
                {
                    "id": "f-anchored",
                    "severity": "blocker",
                    "category": "security",
                    "confidence": "high",
                    "location": "src/auth.rs:18",
                    "quote": "return true;",
                    "summary": "Auth bypass on missing token",
                },
                {
                    "id": "f-unanchored",
                    "severity": "major",
                    "category": "correctness",
                    "confidence": "high",
                    "location": "src/auth.rs:19",
                    "quote": "return true;",
                    "summary": "Flagged unanchored by Manvi",
                },
                {
                    "id": "f-no-quote",
                    "severity": "nit",
                    "location": "src/auth.rs:20",
                    "quote": "   ",
                    "summary": "Missing quote must be rejected",
                },
            ]
        },
        "comments": [],
    }
    adapted, pre_rejected, reasons = bench.adapt_manvi_findings(manvi_payload)
    assert len(adapted) == 1
    assert adapted[0]["severity"] == "critical"
    assert adapted[0]["file"] == "src/auth.rs"
    assert adapted[0]["line"] == 18
    assert adapted[0]["evidence_snippet"] == "return true;"
    assert pre_rejected == 2
    assert any("unanchored" in r for r in reasons)
    assert any("quote" in r or "evidence" in r for r in reasons)


# ---------------------------------------------------------------------------
# 9. Live-mode non-fallback, Lappi-PR external contract & ablation statistics
# ---------------------------------------------------------------------------


def test_live_mode_never_falls_back_to_fixture_replay_and_classifies_missing_binaries(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    bench = _import_harness()

    def _forbid_replay(*_args, **_kwargs):
        raise AssertionError("--mode live must NEVER invoke _run_fixture_replay_arm")

    monkeypatch.setattr(bench, "_run_fixture_replay_arm", _forbid_replay)

    # Create a tiny single-case v2 manifest pointing to one real v2 bundle
    v2_manifest = json.loads(V2_MANIFEST_PATH.read_text(encoding="utf-8"))
    single_case = dict(v2_manifest["cases"][0])
    mini_manifest = dict(v2_manifest)
    mini_manifest["cases"] = [single_case]

    # Bypass 5-language check by calling main on full v2 manifest with non-existent binaries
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
            str(tmp_path / "missing_manvi"),
            "--devcouncil-bin",
            str(tmp_path / "missing_devcouncil"),
            "--dcverify-bin",
            str(tmp_path / "missing_dcverify"),
            "--lappi-socket",
            str(tmp_path / "missing_lappi.sock"),
            "--out",
            str(out_dir),
        ]
    )
    assert rc == 0
    summary = json.loads((out_dir / "summary.json").read_text(encoding="utf-8"))
    for arm in ("manvi_full", "devcouncil_prgate", "devcouncil_dcverify", "lappi_pr_first_pass"):
        arm_sum = summary["arms"][arm]
        assert arm_sum["status"] == "unverified"
        assert arm_sum["usable_runs"] == 0
        assert arm_sum["infra_failures"]["count"] == len(v2_manifest["cases"]) * 3


def test_live_mode_with_ablation_arms_lappi_socket_and_paired_lifts(tmp_path: Path) -> None:
    import socket
    import stat
    import tempfile
    import threading

    bench = _import_harness()

    # Build a structured (file, start_line, end_line, severity) lookup from the v3 manifest
    # so fake_manvi.py matches added hunk line ranges without grepping for leaked BUG comments.
    v3_manifest = json.loads(V3_MANIFEST_PATH.read_text(encoding="utf-8"))
    target_ranges_path = tmp_path / "target_ranges.json"
    target_ranges: dict[str, list[dict]] = {}
    for case in v3_manifest["cases"]:
        target_ranges[case["head_sha"]] = [
            {
                "file": d["file"],
                "start_line": int(d["start_line"]),
                "end_line": int(d["end_line"]),
                "severity": "blocker" if d["severity"] == "critical" else "major",
            }
            for d in case["ground_truth_defects"]
        ]
    target_ranges_path.write_text(json.dumps(target_ranges), encoding="utf-8")

    # Fake manvi binary that respects --no-devmap and --no-devcouncil flags using structured line-range matching
    fake_manvi = tmp_path / "fake_manvi.py"
    fake_manvi.write_text(
        f"""#!/usr/bin/env python3
import json, subprocess, sys
args = sys.argv[1:]
no_devmap = "--no-devmap" in args
no_devcouncil = "--no-devcouncil" in args
checkout = args[args.index("--checkout") + 1]
base = args[args.index("--base") + 1]
head = args[args.index("--head") + 1]
with open({str(target_ranges_path)!r}, encoding="utf-8") as fh:
    ranges = json.load(fh).get(head, [])
diff = subprocess.check_output(["git", "-C", checkout, "diff", f"{{base}}..{{head}}"], text=True)
findings = []
matched = set()
cur_file = None
line_no = 0
for raw in diff.splitlines():
    if raw.startswith("+++ b/"):
        cur_file = raw[6:].strip()
    elif raw.startswith("@@ "):
        part = raw.split("+")[1].split(" ")[0].split(",")[0]
        line_no = int(part)
    elif raw.startswith("+") and not raw.startswith("+++"):
        text = raw[1:]
        if cur_file and text.strip():
            for idx, r in enumerate(ranges):
                if idx in matched:
                    continue
                if r["file"] == cur_file and r["start_line"] <= line_no <= r["end_line"]:
                    if not (no_devmap and cur_file.endswith(".rs")):
                        if not (no_devcouncil and cur_file.endswith(".go")):
                            matched.add(idx)
                            findings.append({{
                                "id": f"f-{{cur_file}}-{{line_no}}",
                                "severity": r["severity"],
                                "category": "correctness",
                                "confidence": "high",
                                "location": f"{{cur_file}}:{{line_no}}",
                                "quote": text.strip(),
                                "summary": "Detected defect in added hunk range",
                            }})
        line_no += 1
    elif raw.startswith(" "):
        line_no += 1
res = {{
    "ok": True,
    "review_record": {{"findings": findings}},
    "comments": [],
    "unanchored_findings": [],
    "budget": {{"input_tokens": 120, "output_tokens": 40, "unpriced": True}},
    "verdict": {{"recommendation": "changes_required" if findings else "no_concerns_found"}},
}}
print(json.dumps(res))
sys.exit(10 if findings else 0)
""",
        encoding="utf-8",
    )
    fake_manvi.chmod(fake_manvi.stat().st_mode | stat.S_IEXEC)

    # Structured set of defective file paths for the fake Lappi socket server (no BUG comment grepping)
    defective_files = {
        d["file"] for case in v3_manifest["cases"] for d in case["ground_truth_defects"]
    }

    # Fake Lappi Unix socket server implementing the exact JSON-line code.defect_class contract
    sock_dir = tempfile.mkdtemp(prefix="lappi-")
    sock_path = Path(sock_dir) / "qd.sock"
    stop_evt = threading.Event()
    srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    srv.bind(str(sock_path))
    srv.listen(16)
    srv.settimeout(0.2)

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
                data = b""
                while not data.endswith(b"\n"):
                    chunk = conn.recv(65536)
                    if not chunk:
                        break
                    data += chunk
                if not data:
                    continue
                req = json.loads(data.decode("utf-8"))
                ctx = base64.b64decode(req["context_b64"]).decode("utf-8", errors="replace")
                first_line = ctx.splitlines()[0] if ctx.splitlines() else ""
                ctx_file = first_line[len("file: "):].strip() if first_line.startswith("file: ") else ""
                is_buggy = ctx_file in defective_files
                reply = {
                    "status": "ok",
                    "backend": "test-lappi",
                    "slots": {
                        "defect_class": {
                            "value": "logic" if is_buggy else "clean",
                            "conformal_set": ["logic"] if is_buggy else ["clean"],
                            "score": 0.91,
                            "noul": False,
                            "degraded": False,
                        },
                        "defect_span": {
                            "value": {"start_line": 1, "end_line": 1} if is_buggy else None,
                            "conformal_set": [],
                            "score": 0.85,
                            "noul": not is_buggy,
                            "degraded": False,
                        },
                    },
                }
                conn.sendall((json.dumps(reply) + "\n").encode("utf-8"))

    t = threading.Thread(target=_serve_lappi, daemon=True)
    t.start()
    try:
        out_dir = tmp_path / "live_ablation_out"
        rc = bench.main(
            [
                "--corpus",
                str(V3_MANIFEST_PATH),
                "--mode",
                "live",
                "--repeats",
                "3",
                "--n-boot",
                "200",
                "--arms",
                "manvi_full,manvi_no_devmap,manvi_no_devcouncil,manvi_bare_llm,lappi_pr_first_pass,lappi_pr_plus_manvi_full",
                "--manvi-bin",
                str(fake_manvi),
                "--lappi-socket",
                str(sock_path),
                "--out",
                str(out_dir),
            ]
        )
        assert rc == 0
        summary = json.loads((out_dir / "summary.json").read_text(encoding="utf-8"))

        # Check escalation and miss-rate metrics on Lappi-PR arms
        for lappi_arm in ("lappi_pr_first_pass", "lappi_pr_plus_manvi_full"):
            metrics = summary["arms"][lappi_arm]["metrics"]
            assert "first_pass_escalation_rate" in metrics
            assert "first_pass_miss_rate" in metrics
            assert metrics["first_pass_escalation_rate"]["median"] is not None
            assert metrics["first_pass_miss_rate"]["median"] is not None
            assert "p50" in metrics["precision"] and "p95" in metrics["precision"]

        # Check paired ablation lifts for DevMap, DevCouncil, and Lappi-PR
        lifts = summary["ablation_lifts"]
        for integration in ("devmap", "devcouncil", "lappi_pr"):
            assert integration in lifts, f"Missing paired ablation lift for {integration}"
            assert "recall" in lifts[integration]
            assert "ci_95_low" in lifts[integration]["recall"]
            assert "ci_95_high" in lifts[integration]["recall"]
    finally:
        stop_evt.set()
        srv.close()
        t.join(timeout=2.0)


def test_parity_doc_links_to_existing_committed_benchmark_results() -> None:
    text = PARITY_DOC_PATH.read_text(encoding="utf-8")
    # Must reference a committed summary.json path under benchmarks/results/ that actually exists
    matches = re.findall(r"benchmarks/results/[A-Za-z0-9._/-]+/summary\.json", text)
    assert matches, "docs/parity/pr-review.md must link to at least one committed benchmarks/results/.../summary.json"
    for rel_path in matches:
        full_path = REPO_ROOT / rel_path
        assert full_path.is_file(), f"Parity doc references non-existent result artifact: {rel_path}"


# ---------------------------------------------------------------------------
# 10. Live adapter fixes: degraded pr-gate, sandbox_home local Manvi, dcverify JSON
# ---------------------------------------------------------------------------


def _sample_case() -> dict:
    return {
        "id": "rust-injected-test-01",
        "language": "rust",
        "category": "injected",
        "base_sha": "a" * 40,
        "head_sha": "b" * 40,
        "ground_truth_defects": [
            {
                "id": "d-1",
                "file": "src/lib.rs",
                "start_line": 42,
                "end_line": 44,
                "bug_class": "panic_on_untrusted_input",
                "severity": "high",
                "evidence_rationale": "Unchecked unwrap on untrusted input.",
            }
        ],
    }


def test_run_live_prgate_scores_degraded_advisory_exit2_and_fails_closed_on_errors(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    bench = _import_harness()
    case = _sample_case()

    # 1. Exit code 2 + --mode advisory + valid JSON with error_code=="degraded" must be scored as ok
    degraded_payload = {
        "schema": "devcouncil.pr_gate/v1",
        "outcome": "error",
        "exit_code": 2,
        "mode": "advisory",
        "error_code": "degraded",
        "summary": {"degraded": 2, "advisory_findings": 1},
        "degraded": [
            {"code": "blast_impact_incomplete", "message": "Impact walk stopped at depth 3"},
            {"code": "stub_ast_degraded", "message": "Stub AST parser degraded"},
        ],
        "findings": [
            {
                "id": "GAP-1",
                "gap_type": "panic_on_untrusted_input",
                "severity": "high",
                "path": "src/lib.rs",
                "line": 43,
                "message": "Unchecked unwrap on untrusted input",
            }
        ],
    }

    monkeypatch.setattr(
        subprocess,
        "run",
        lambda *a, **kw: subprocess.CompletedProcess(a[0], 2, stdout=json.dumps(degraded_payload), stderr=""),
    )
    rec = bench._run_live_prgate(
        devcouncil_bin="devcouncil",
        worktree_dir=tmp_path,
        case=case,
        rep=0,
        rng_seed=1,
        timeout_s=10.0,
        sandbox_home=tmp_path / "home",
    )
    assert rec["status"] == "ok"
    assert rec["stop_reason"] == "ok_degraded"
    assert rec["degraded"] is True
    assert rec["degraded_count"] == 2
    assert rec["degraded_checks"] == ["blast_impact_incomplete", "stub_ast_degraded"]
    assert rec["tp"] == 1
    assert rec["fp"] == 0
    assert rec["fn"] == 0
    assert rec["findings_count"] == 1
    assert rec["shallow_bundle_degraded"] is True
    assert rec["shallow_bundle_degraded_checks"] == ["blast_impact_incomplete"]
    assert rec["rejected_finding_details"] == []
    assert bench.usable_rows([rec]) == []
    arm_sum = bench.summarize_arm("devcouncil_prgate", [rec], repeats=1, rng_seed=0)
    assert arm_sum["status"] == "degraded"
    assert arm_sum["usable_runs"] == 0
    assert arm_sum["degraded_runs"]["count"] == 1
    assert arm_sum["degraded_runs"]["shallow_bundle_degraded_runs"] == 1

    # 2. Exit code 64 (usage error) must still fail with infra_error
    monkeypatch.setattr(
        subprocess,
        "run",
        lambda *a, **kw: subprocess.CompletedProcess(a[0], 64, stdout="", stderr="unknown flag"),
    )
    rec64 = bench._run_live_prgate(
        devcouncil_bin="devcouncil",
        worktree_dir=tmp_path,
        case=case,
        rep=0,
        rng_seed=1,
        timeout_s=10.0,
        sandbox_home=tmp_path / "home",
    )
    assert rec64["status"] == "infra_error"
    assert rec64["stop_reason"] == "error:ExitCode64"

    # 3. Non-JSON output on exit code 2 must fail with infra_error
    monkeypatch.setattr(
        subprocess,
        "run",
        lambda *a, **kw: subprocess.CompletedProcess(a[0], 2, stdout="fatal panic: nil pointer", stderr=""),
    )
    rec_badjson = bench._run_live_prgate(
        devcouncil_bin="devcouncil",
        worktree_dir=tmp_path,
        case=case,
        rep=0,
        rng_seed=1,
        timeout_s=10.0,
        sandbox_home=tmp_path / "home",
    )
    assert rec_badjson["status"] == "infra_error"
    assert rec_badjson["stop_reason"] == "error:ExitCode2"

    # 4. Exit code 2 with non-degraded error_code must fail with infra_error
    crash_payload = {
        "schema": "devcouncil.pr_gate/v1",
        "outcome": "error",
        "exit_code": 2,
        "mode": "advisory",
        "error_code": "git_diff_failed",
        "findings": [],
    }
    monkeypatch.setattr(
        subprocess,
        "run",
        lambda *a, **kw: subprocess.CompletedProcess(a[0], 2, stdout=json.dumps(crash_payload), stderr=""),
    )
    rec_crash = bench._run_live_prgate(
        devcouncil_bin="devcouncil",
        worktree_dir=tmp_path,
        case=case,
        rep=0,
        rng_seed=1,
        timeout_s=10.0,
        sandbox_home=tmp_path / "home",
    )
    assert rec_crash["status"] == "infra_error"
    assert rec_crash["stop_reason"] == "error:PRGateError:git_diff_failed"


def test_run_live_manvi_writes_loopback_config_in_sandbox_home_and_blocks_egress(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    bench = _import_harness()
    case = _sample_case()
    sandbox_home = tmp_path / "sandbox_home"
    captured: dict = {}

    def _fake_run(cmd, **kwargs):
        captured["cmd"] = cmd
        captured["env"] = kwargs["env"]
        cfg_path = Path(kwargs["env"]["MANVI_USER_CONFIG"])
        captured["config_text"] = cfg_path.read_text(encoding="utf-8")
        payload = {
            "ok": True,
            "review_record": {
                "findings": [
                    {
                        "id": "f1",
                        "severity": "major",
                        "category": "correctness",
                        "confidence": "high",
                        "location": "src/lib.rs:43",
                        "quote": "raw.parse().unwrap()",
                        "summary": "Unchecked unwrap",
                    }
                ]
            },
            "comments": [],
            "unanchored_findings": [],
            "budget": {"input_tokens": 100, "output_tokens": 30, "unpriced": True},
        }
        return subprocess.CompletedProcess(cmd, 10, stdout=json.dumps(payload), stderr="")

    monkeypatch.setattr(subprocess, "run", _fake_run)

    rec = bench._run_live_manvi(
        arm="manvi_full",
        manvi_bin="manvi",
        worktree_dir=tmp_path,
        case=case,
        rep=0,
        rng_seed=7,
        timeout_s=30.0,
        sandbox_home=sandbox_home,
        manvi_provider="local",
        manvi_local_base_url="http://127.0.0.1:8089/v1",
        manvi_local_model="qwen2.5-coder-0.5b",
        manvi_local_context_window=16384,
    )
    assert rec["status"] == "ok"
    assert rec["tp"] == 1
    assert rec["cost_usd"] == 0.0
    assert captured["env"]["MANVI_PR_REVIEW_PROVIDER"] == "local"
    assert captured["env"]["MANVI_PR_REVIEW_ALLOW_EGRESS"] == ""
    assert captured["env"]["MANVI_LLM_LOCAL_CONTEXT_WINDOW"] == "16384"
    cfg_path = Path(captured["env"]["MANVI_USER_CONFIG"])
    assert str(cfg_path).startswith(str(sandbox_home))
    assert "llm.local.base_url: http://127.0.0.1:8089/v1" in captured["config_text"]
    assert "llm.local.model: qwen2.5-coder-0.5b" in captured["config_text"]
    # User config must NOT contain llm.local.context_window (Manvi loadUserConfig refuses non-allowlisted keys)
    assert "llm.local.context_window" not in captured["config_text"]

    # Non-loopback endpoints must fail closed before launching subprocess
    for bad_url in ("https://api.openai.com/v1", "http://192.168.1.5:8000/v1", "http://10.0.0.2:8080/v1"):
        bad_rec = bench._run_live_manvi(
            arm="manvi_full",
            manvi_bin="manvi",
            worktree_dir=tmp_path,
            case=case,
            rep=0,
            rng_seed=7,
            timeout_s=30.0,
            sandbox_home=sandbox_home,
            manvi_provider="local",
            manvi_local_base_url=bad_url,
            manvi_local_model="qwen2.5-coder-0.5b",
            manvi_local_context_window=16384,
        )
        assert bad_rec["status"] == "infra_error"
        assert bad_rec["stop_reason"] == "error:NonLoopbackLocalEndpoint"


def test_run_live_dcverify_surfaces_invalid_json_and_adapts_wire_findings(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    bench = _import_harness()
    case = _sample_case()

    # 1. Malformed JSON stdout must fail with infra_error / error:InvalidJSON
    monkeypatch.setattr(
        subprocess,
        "run",
        lambda *a, **kw: subprocess.CompletedProcess(a[0], 0, stdout="not-json{{{", stderr=""),
    )
    bad_rec = bench._run_live_dcverify(
        dcverify_bin="dcverify",
        case=case,
        diff_text="diff --git a/src/lib.rs b/src/lib.rs\n",
        rep=0,
        rng_seed=1,
        timeout_s=10.0,
        worktree_dir=tmp_path,
        sandbox_home=tmp_path / "home",
    )
    assert bad_rec["status"] == "infra_error"
    assert bad_rec["stop_reason"] == "error:InvalidJSON"

    # 2. Valid WireFinding payload is adapted and scored
    wire_payload = {
        "ok": True,
        "findings": [
            {
                "gate": "stub_detection",
                "severity": "blocking",
                "strength": "proven",
                "path": "src/lib.rs",
                "line": 42,
                "evidence": "todo!()",
                "message": "Placeholder stub",
            }
        ],
    }
    monkeypatch.setattr(
        subprocess,
        "run",
        lambda *a, **kw: subprocess.CompletedProcess(a[0], 0, stdout=json.dumps(wire_payload), stderr=""),
    )
    ok_rec = bench._run_live_dcverify(
        dcverify_bin="dcverify",
        case=case,
        diff_text="diff --git a/src/lib.rs b/src/lib.rs\n",
        rep=0,
        rng_seed=1,
        timeout_s=10.0,
        worktree_dir=tmp_path,
        sandbox_home=tmp_path / "home",
    )
    assert ok_rec["status"] == "ok"
    assert ok_rec["tp"] == 1
    assert ok_rec["findings_count"] == 1


def test_v3_corpus_readme_lists_swift_and_injected_cases_clear_upstream_head_sha() -> None:
    readme = (CORPUS_DIR / "README.md").read_text(encoding="utf-8")
    coverage_line = next(line for line in readme.splitlines() if line.startswith("- **Languages**:"))
    assert "Swift" in coverage_line

    v3_manifest = json.loads(V3_MANIFEST_PATH.read_text(encoding="utf-8"))
    injected = [c for c in v3_manifest["cases"] if c["category"] == "injected"]
    assert len(injected) == 5
    for c in injected:
        assert c["upstream_head_sha"] is None, f"{c['id']}: synthetic injected case must not set upstream_head_sha"
        assert SHA40_RE.match(c["upstream_base_sha"]), f"{c['id']}: upstream_base_sha must remain pinned"


def test_degraded_runs_excluded_from_usable_and_block_verified_lifts() -> None:
    bench = _import_harness()
    ok_rows = [
        {
            "arm": "manvi_full",
            "case_id": "go-1",
            "rep": rep,
            "status": "ok",
            "stop_reason": "ok",
            "degraded": False,
            "errors": [],
            "tokens_used": 100,
            "tp": 1,
            "fp": 0,
            "fn": 0,
            "severity_matches": 1,
            "findings_count": 1,
            "rejected_findings": 0,
            "wall_clock_latency_s": 1.0 + rep * 0.1,
            "cost_usd": 0.0,
        }
        for rep in range(3)
    ]
    degraded_rows = [
        {
            "arm": "manvi_no_devmap",
            "case_id": "go-1",
            "rep": rep,
            "status": "ok",
            "stop_reason": "ok_degraded",
            "degraded": True,
            "degraded_checks": ["diagnostics_dead_incomplete"],
            "errors": [],
            "tokens_used": 100,
            "tp": 1,
            "fp": 0,
            "fn": 0,
            "severity_matches": 1,
            "findings_count": 1,
            "rejected_findings": 0,
            "wall_clock_latency_s": 1.0,
            "cost_usd": 0.0,
        }
        for rep in range(3)
    ]

    assert bench.usable_rows(degraded_rows) == []
    full_sum = bench.summarize_arm("manvi_full", ok_rows, repeats=3, rng_seed=0, n_boot=100)
    deg_sum = bench.summarize_arm("manvi_no_devmap", degraded_rows, repeats=3, rng_seed=0, n_boot=100)
    assert full_sum["status"] == "verified"
    assert deg_sum["status"] == "degraded"
    assert deg_sum["usable_runs"] == 0
    assert deg_sum["unverified_reason"] == "shallow_bundle_degraded"

    # Partial degradation (1 degraded + 1 clean) must still mark arm degraded
    mixed_rows = [degraded_rows[0], {**degraded_rows[1], "stop_reason": "ok", "degraded": False, "degraded_checks": []}]
    mixed_sum = bench.summarize_arm("manvi_no_devmap", mixed_rows, repeats=2, rng_seed=0, n_boot=100)
    assert mixed_sum["status"] == "degraded"
    assert mixed_sum["usable_runs"] == 1
    assert mixed_sum["degraded_runs"]["count"] == 1

    lifts = bench.compute_ablation_lifts(
        {"manvi_full": full_sum, "manvi_no_devmap": deg_sum},
        n_boot=100,
        rng_seed=0,
    )
    assert lifts["devmap"]["status"] == "unverified"
    assert lifts["devmap"]["baseline_arm_status"] == "degraded"


def test_hundred_percent_rejected_and_zero_tp_arms_are_unverified_and_block_lifts() -> None:
    bench = _import_harness()
    good_rows = [
        {
            "arm": "manvi_full",
            "case_id": "go-1",
            "rep": rep,
            "status": "ok",
            "stop_reason": "ok",
            "errors": [],
            "tokens_used": 100,
            "tp": 1,
            "fp": 0,
            "fn": 0,
            "severity_matches": 1,
            "findings_count": 1,
            "rejected_findings": 0,
            "wall_clock_latency_s": 1.0,
            "cost_usd": 0.0,
        }
        for rep in range(3)
    ]
    all_rejected_rows = [
        {
            "arm": "manvi_no_devcouncil",
            "case_id": "go-1",
            "rep": rep,
            "status": "ok",
            "stop_reason": "ok",
            "errors": [],
            "tokens_used": 100,
            "tp": 0,
            "fp": 0,
            "fn": 1,
            "severity_matches": 0,
            "findings_count": 0,
            "rejected_findings": 3,
            "wall_clock_latency_s": 1.0,
            "cost_usd": 0.0,
        }
        for rep in range(3)
    ]
    zero_tp_rows = [
        {
            "arm": "manvi_bare_llm",
            "case_id": "go-1",
            "rep": rep,
            "status": "ok",
            "stop_reason": "ok",
            "errors": [],
            "tokens_used": 100,
            "tp": 0,
            "fp": 2,
            "fn": 1,
            "severity_matches": 0,
            "findings_count": 2,
            "rejected_findings": 0,
            "wall_clock_latency_s": 1.0,
            "cost_usd": 0.0,
        }
        for rep in range(3)
    ]

    full_sum = bench.summarize_arm("manvi_full", good_rows, repeats=3, rng_seed=0, n_boot=100)
    rej_sum = bench.summarize_arm("manvi_no_devcouncil", all_rejected_rows, repeats=3, rng_seed=0, n_boot=100)
    ztp_sum = bench.summarize_arm("manvi_bare_llm", zero_tp_rows, repeats=3, rng_seed=0, n_boot=100)

    assert full_sum["status"] == "verified"
    assert rej_sum["status"] == "unverified"
    assert rej_sum["unverified_reason"] == "all_findings_rejected"
    assert "all_findings_rejected" in rej_sum["validity_failures"]
    assert "zero_true_positives_on_defective_corpus" in rej_sum["validity_failures"]

    assert ztp_sum["status"] == "unverified"
    assert ztp_sum["unverified_reason"] == "zero_true_positives_on_defective_corpus"

    lifts = bench.compute_ablation_lifts(
        {
            "manvi_full": full_sum,
            "manvi_no_devcouncil": rej_sum,
            "manvi_bare_llm": ztp_sum,
        },
        n_boot=100,
        rng_seed=0,
    )
    assert lifts["devcouncil"]["status"] == "unverified"
    assert lifts["full_vs_bare_llm"]["status"] == "unverified"


def test_live_manvi_and_prgate_preserve_rejection_and_degradation_diagnostics(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    bench = _import_harness()
    case = _sample_case()

    manvi_payload = {
        "ok": True,
        "review_record": {
            "findings": [
                {
                    "id": "f-1",
                    "severity": "major",
                    "category": "correctness",
                    "confidence": "high",
                    "location": "src/lib.rs:43",
                    "quote": "raw.parse().unwrap()",
                    "summary": "Unanchored finding",
                }
            ]
        },
        "comments": [],
        "unanchored_findings": ["f-1"],
        "degraded": [
            {"code": "response_format_dropped", "reviewer_id": "r1", "detail": "fallback unconstrained"}
        ],
        "budget": {"input_tokens": 50, "output_tokens": 20, "unpriced": True},
    }
    monkeypatch.setattr(
        subprocess,
        "run",
        lambda *a, **kw: subprocess.CompletedProcess(a[0], 10, stdout=json.dumps(manvi_payload), stderr=""),
    )
    mrec = bench._run_live_manvi(
        arm="manvi_full",
        manvi_bin="manvi",
        worktree_dir=tmp_path,
        case=case,
        rep=0,
        rng_seed=1,
        timeout_s=10.0,
        sandbox_home=tmp_path / "manvi_home",
        manvi_provider="local",
        manvi_local_base_url="http://127.0.0.1:8000/v1",
        manvi_local_model="qwen",
        manvi_local_context_window=8192,
    )
    assert mrec["degraded"] is True
    assert mrec["stop_reason"] == "ok_degraded"
    assert mrec["degraded_count"] == 1
    assert mrec["degraded_checks"] == ["response_format_dropped"]
    assert mrec["raw_findings_count"] == 1
    assert mrec["findings_count"] == 0
    assert len(mrec["rejected_finding_details"]) == 1
    assert mrec["rejected_finding_details"][0]["raw_path"] == "src/lib.rs"
    assert mrec["rejected_finding_details"][0]["raw_line"] == 43
    assert mrec["rejected_finding_details"][0]["quote"] == "raw.parse().unwrap()"
    assert mrec["rejected_finding_details"][0]["reason"] == "unanchored_finding:f-1"

    prgate_payload = {
        "schema": "devcouncil.pr_gate/v1",
        "outcome": "passed",
        "exit_code": 0,
        "mode": "advisory",
        "summary": {"degraded": 0, "advisory_findings": 1},
        "degraded": [],
        "findings": [
            {
                "id": "GAP-MISSING-LINE",
                "gap_type": "unwired_file",
                "severity": "high",
                "path": "src/lib.rs",
                "message": "Changed or added file is not imported.",
            }
        ],
    }
    monkeypatch.setattr(
        subprocess,
        "run",
        lambda *a, **kw: subprocess.CompletedProcess(a[0], 0, stdout=json.dumps(prgate_payload), stderr=""),
    )
    prec = bench._run_live_prgate(
        devcouncil_bin="devcouncil",
        worktree_dir=tmp_path,
        case=case,
        rep=0,
        rng_seed=1,
        timeout_s=10.0,
        sandbox_home=tmp_path / "prgate_home",
    )
    assert prec["raw_findings_count"] == 1
    assert prec["findings_count"] == 0
    assert len(prec["rejected_finding_details"]) == 1
    assert prec["rejected_finding_details"][0]["raw_path"] == "src/lib.rs"
    assert prec["rejected_finding_details"][0]["raw_line"] is None
    assert "missing or invalid line number" in prec["rejected_finding_details"][0]["reason"]


def _import_comparator():
    import importlib.util

    comp_path = Path(__file__).resolve().parent / "compare_pr_review_runs.py"
    spec = importlib.util.spec_from_file_location("compare_pr_review_runs", comp_path)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def _make_attested_summary(
    *,
    schema_version: int = 3,
    corpus_version: str = "3.0.0",
    execution_mode: str = "live",
    provider: str = "local",
    endpoint_class: str = "loopback",
    resolved_endpoint: str = "http://127.0.0.1:8000/v1",
    models_used: list[str] | None = None,
    manvi_version: str = "v0.9.0",
    manvi_commit: str = "1111111111111111111111111111111111111111",
    attested: bool = True,
    recall_per_rep: tuple[float, float, float] = (0.4, 0.4, 0.4),
) -> dict:
    models = ["qwen2.5-coder:32b"] if models_used is None else models_used
    per_repeat = {
        str(i): {
            "usable_prs": 15,
            "tp": int(round(r * 10)),
            "fp": 0,
            "fn": 10 - int(round(r * 10)),
            "rejected_findings": 0,
            "precision": 1.0,
            "recall": r,
            "fp_per_pr": 0.0,
            "severity_accuracy": 1.0,
            "wall_clock_latency_s": 1.0,
            "cost_usd_per_review": 0.0,
        }
        for i, r in enumerate(recall_per_rep)
    }
    return {
        "schema_version": schema_version,
        "generated_at": "2027-01-01T00:00:00+00:00",
        "corpus_version": corpus_version,
        "corpus_cases": 15,
        "languages": ["go", "python", "rust", "swift", "typescript"],
        "repeats": 3,
        "seed": 20261215,
        "n_boot": 200,
        "execution_mode": execution_mode,
        "provenance": {
            "provenance_schema_version": 1,
            "execution_mode": execution_mode,
            "manvi": {
                "provider": provider,
                "endpoint_class": endpoint_class,
                "resolved_endpoint": resolved_endpoint,
                "models_used": models,
                "manvi_version": manvi_version,
                "manvi_commit": manvi_commit,
                "attested": attested,
                "attested_records": 45 if attested else 0,
                "unattested_records": 0 if attested else 45,
                "mixed_endpoints": False,
                "mixed_models": False,
                "mixed_commits": False,
            },
            "binaries": {
                "manvi": {
                    "version": manvi_version,
                    "commit": manvi_commit,
                    "source": "attestation" if attested else "probe",
                },
                "devcouncil": {"version": "devcouncil 0.4.0", "commit": "aaaaaaa"},
                "devmap": {"version": "devmap 0.4.0", "commit": "bbbbbbb"},
                "dcverify": {"version": "dcverify 0.4.0", "commit": "ccccccc"},
                "lappi_pr": {"socket": None, "version": None, "commit": None, "backend": None},
            },
        },
        "arms": {
            "manvi_work_review_pr": {
                "arm": "manvi_work_review_pr",
                "status": "verified",
                "execution_modes": [execution_mode],
                "requested_repeats": 3,
                "completed_repeats": 3,
                "total_records": 45,
                "usable_runs": 45,
                "per_repeat": per_repeat,
            }
        },
        "ablation_lifts": {},
        "paired_deltas_vs_baseline": {},
    }


def test_live_manvi_record_captures_attested_provenance(monkeypatch, tmp_path: Path) -> None:
    bench = _import_harness()
    case = {
        "id": "prov-case-1",
        "language": "go",
        "category": "logic",
        "base_sha": "a" * 40,
        "head_sha": "b" * 40,
        "ground_truth_defects": [],
    }
    manvi_payload = {
        "ok": True,
        "manvi_version": "v0.9.2",
        "manvi_commit": "0123456789abcdef0123456789abcdef01234567",
        "provider": {
            "name": "local",
            "endpoint_class": "loopback",
            "resolved_endpoint": "http://127.0.0.1:11434/v1",
            "models_used": ["qwen2.5-coder:32b"],
        },
        "attestation": {
            "schema": "manvi.pr_review_attestation/v1",
            "key_id": "pinned-bench-key",
            "signature": "c2lnbmF0dXJl",
            "manvi_version": "v0.9.2",
            "manvi_commit": "0123456789abcdef0123456789abcdef01234567",
            "provider_name": "local",
            "endpoint_class": "loopback",
            "resolved_endpoint": "http://127.0.0.1:11434/v1",
            "models_used": ["qwen2.5-coder:32b"],
        },
        "budget": {"input_tokens": 200, "output_tokens": 50, "unpriced": True},
        "comments": [],
        "review_record": {"findings": []},
        "degraded": [],
    }
    monkeypatch.setattr(
        subprocess,
        "run",
        lambda *a, **kw: subprocess.CompletedProcess(a[0], 0, stdout=json.dumps(manvi_payload), stderr=""),
    )
    rec = bench._run_live_manvi(
        arm="manvi_work_review_pr",
        manvi_bin="manvi",
        worktree_dir=tmp_path,
        case=case,
        rep=0,
        rng_seed=42,
        timeout_s=10.0,
        sandbox_home=tmp_path / "manvi_home",
        manvi_provider="local",
        manvi_local_base_url="http://127.0.0.1:11434/v1",
        manvi_local_model="qwen2.5-coder:32b",
        binary_versions={
            "devcouncil": {"version": "devcouncil 0.4.0", "commit": "abc1234"},
            "devmap": {"version": "devmap 0.4.0", "commit": "def5678"},
            "dcverify": {"version": "dcverify 0.4.0", "commit": "fed9876"},
        },
    )
    prov = rec["provenance"]
    assert prov["attested"] is True
    assert prov["manvi_version"] == "v0.9.2"
    assert prov["manvi_commit"] == "0123456789abcdef0123456789abcdef01234567"
    assert prov["provider"] == "local"
    assert prov["endpoint_class"] == "loopback"
    assert prov["resolved_endpoint"] == "http://127.0.0.1:11434/v1"
    assert prov["models_used"] == ["qwen2.5-coder:32b"]
    assert prov["devcouncil_version"] == "devcouncil 0.4.0"
    assert prov["devmap_version"] == "devmap 0.4.0"
    assert prov["dcverify_version"] == "dcverify 0.4.0"


def test_comparator_fails_closed_on_mismatches_and_legacy_baseline(tmp_path: Path) -> None:
    comp = _import_comparator()
    base = _make_attested_summary(
        manvi_version="v0.9.0",
        manvi_commit="1111111111111111111111111111111111111111",
        recall_per_rep=(0.3, 0.4, 0.5),
    )
    cand = _make_attested_summary(
        manvi_version="v0.9.1",
        manvi_commit="2222222222222222222222222222222222222222",
        recall_per_rep=(0.6, 0.7, 0.8),
    )

    # Compatible attested runs with different Manvi commits succeed and report binary version diffs.
    report = comp.compare_summaries(base, cand, n_boot=200, rng_seed=7)
    assert report["compatible"] is True
    assert report["binary_version_diffs"]["manvi"]["changed"] is True
    assert report["binary_version_diffs"]["manvi"]["baseline"]["commit"] == "1111111111111111111111111111111111111111"
    assert report["binary_version_diffs"]["manvi"]["candidate"]["commit"] == "2222222222222222222222222222222222222222"
    assert report["arms"]["manvi_work_review_pr"]["recall"]["median"] == pytest.approx(0.3, abs=1e-6)

    # Each incompatibility must fail closed.
    bad_cases = [
        ("schema", _make_attested_summary(schema_version=2), "schema_version_mismatch"),
        ("corpus", _make_attested_summary(corpus_version="2.0.0"), "corpus_version_mismatch"),
        ("mode", _make_attested_summary(execution_mode="fixture-replay"), "execution_mode_mismatch"),
        ("provider", _make_attested_summary(provider="anthropic"), "provider_mismatch"),
        ("endpoint_class", _make_attested_summary(endpoint_class="anthropic_api"), "endpoint_class_mismatch"),
        ("endpoint", _make_attested_summary(resolved_endpoint="http://127.0.0.1:9999/v1"), "endpoint_mismatch"),
        ("model", _make_attested_summary(models_used=["deepseek-coder:33b"]), "model_mismatch"),
        ("unattested", _make_attested_summary(attested=False), "candidate_manvi_unattested"),
    ]
    for label, bad_cand, expected_code in bad_cases:
        with pytest.raises(comp.ProvenanceCompatibilityError) as exc_info:
            comp.compare_summaries(base, bad_cand, n_boot=100, rng_seed=7)
        assert any(expected_code in r for r in exc_info.value.reasons), f"{label}: {exc_info.value.reasons}"

    # Committed legacy summary lacking provenance must be rejected by default and accepted with override.
    legacy_path = Path(__file__).resolve().parent / "results" / "pr-review-2026-12-21-v3" / "summary.json"
    cand_path = tmp_path / "candidate_summary.json"
    cand_path.write_text(json.dumps(cand, indent=2) + "\n", encoding="utf-8")

    rc_blocked = comp.main(["--baseline", str(legacy_path), "--candidate", str(cand_path), "--n-boot", "100"])
    assert rc_blocked == 2

    out_json = tmp_path / "comparison.json"
    rc_override = comp.main(
        [
            "--baseline",
            str(legacy_path),
            "--candidate",
            str(cand_path),
            "--allow-legacy-baseline",
            "--n-boot",
            "100",
            "--out",
            str(out_json),
        ]
    )
    assert rc_override == 0
    written = json.loads(out_json.read_text(encoding="utf-8"))
    assert written["compatible"] is True
    assert "allow_legacy_baseline" in written["overrides_applied"]
    assert "manvi_work_review_pr" in written["arms"]


def test_pr_review_bench_baseline_delegates_to_comparator(tmp_path: Path) -> None:
    bench = _import_harness()
    base_dir = tmp_path / "baseline"
    rc = bench.main(
        [
            "--mode",
            "fixture-replay",
            "--arms",
            "manvi_work_review_pr",
            "--repeats",
            "3",
            "--n-boot",
            "100",
            "--out",
            str(base_dir),
        ]
    )
    assert rc == 0
    base_summary_path = base_dir / "summary.json"
    base_summary = json.loads(base_summary_path.read_text(encoding="utf-8"))
    assert "provenance" in base_summary
    assert base_summary["provenance"]["execution_mode"] == "fixture-replay"

    # Compatible inline --baseline succeeds and writes paired_deltas_vs_baseline + baseline_comparison.
    cand_dir = tmp_path / "candidate"
    rc_ok = bench.main(
        [
            "--mode",
            "fixture-replay",
            "--arms",
            "manvi_work_review_pr",
            "--repeats",
            "3",
            "--n-boot",
            "100",
            "--baseline",
            str(base_summary_path),
            "--out",
            str(cand_dir),
        ]
    )
    assert rc_ok == 0
    cand_summary = json.loads((cand_dir / "summary.json").read_text(encoding="utf-8"))
    assert cand_summary["baseline_comparison"]["compatible"] is True
    assert "manvi_work_review_pr" in cand_summary["paired_deltas_vs_baseline"]

    # Legacy baseline without provenance fails closed (exit code 2) unless --allow-legacy-baseline is passed.
    legacy_summary = dict(base_summary)
    legacy_summary.pop("provenance", None)
    legacy_path = tmp_path / "legacy_summary.json"
    legacy_path.write_text(json.dumps(legacy_summary, indent=2) + "\n", encoding="utf-8")

    rc_fail = bench.main(
        [
            "--mode",
            "fixture-replay",
            "--arms",
            "manvi_work_review_pr",
            "--repeats",
            "3",
            "--n-boot",
            "100",
            "--baseline",
            str(legacy_path),
            "--out",
            str(tmp_path / "blocked"),
        ]
    )
    assert rc_fail == 2

    rc_allow = bench.main(
        [
            "--mode",
            "fixture-replay",
            "--arms",
            "manvi_work_review_pr",
            "--repeats",
            "3",
            "--n-boot",
            "100",
            "--baseline",
            str(legacy_path),
            "--allow-legacy-baseline",
            "--out",
            str(tmp_path / "allowed"),
        ]
    )
    assert rc_allow == 0




