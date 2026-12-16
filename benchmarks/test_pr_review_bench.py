#!/usr/bin/env python3
"""Pytest suite for the multi-language PR review benchmark, ablation harness, and parity matrix.

Covers:
  1. Corpus manifest schema, 5-language coverage (Rust, Go, TypeScript, Swift, Python),
     categories, pinned fixtures, and synthetic sequential SHA rejection.
  2. Removal of hardcoded `_DIFF_RULES` regex fixture replay from `pr_review_bench.py`.
  3. Strict `file:line` citation and evidence snippet enforcement on reviewer findings.
  4. Non-pass error/timeout/skipped classification (`infra_failures` never inflate
     pass rates or reduce FP/PR).
  5. Repeated-run (`n >= 3`) spread (median, IQR, p50/p95, percentile bootstrap 95% CI),
     degeneracy warnings (`ci_degeneracy`), and paired deltas (`aligned_deltas`).
  6. Committed live baseline under `benchmarks/results/pr-review-baseline/` and
     `--baseline` regression gating.
  7. Dated competitor parity matrix (`docs/parity/pr-review.md`) requiring dated
     primary sources for all 5 competitors (including Cursor Bugbot & Graphite Reviewer)
     across capability/pricing columns while keeping unrun metrics `unverified`.
  8. End-to-end live CLI execution (`--mode live --repeats 3`) with isolated git
     worktrees, per-worktree state isolation, all 4 Manvi ablation arms (`--no-devmap`,
     `--no-devcouncil`), `ablation_deltas` (DevMap lift & DevCouncil lift), and
     `--baseline` paired delta gating.
"""
from __future__ import annotations

import json
import math
import os
import re
import stat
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
BASELINE_DIR = BENCH_DIR / "results" / "pr-review-baseline"
BASELINE_SUMMARY_PATH = BASELINE_DIR / "summary.json"
BASELINE_RECORDS_PATH = BASELINE_DIR / "records.json"

REQUIRED_LANGUAGES = {"rust", "go", "typescript", "swift", "python"}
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

MANVI_ABLATION_ARMS = (
    "manvi_work_review_pr",
    "manvi_no_devmap",
    "manvi_no_devcouncil",
    "manvi_no_devmap_no_devcouncil",
)


def _import_harness():
    if not HARNESS_PATH.is_file():
        pytest.fail(f"PR review benchmark harness does not exist yet: {HARNESS_PATH}")
    if str(BENCH_DIR) not in sys.path:
        sys.path.insert(0, str(BENCH_DIR))
    import pr_review_bench  # type: ignore[import-not-found]

    return pr_review_bench


# ---------------------------------------------------------------------------
# 1. Corpus schema, Swift coverage & synthetic SHA rejection
# ---------------------------------------------------------------------------


def test_corpus_manifest_exists_and_valid_schema() -> None:
    assert MANIFEST_PATH.is_file(), f"Missing corpus manifest: {MANIFEST_PATH}"
    manifest = json.loads(MANIFEST_PATH.read_text(encoding="utf-8"))
    assert isinstance(manifest, dict)
    assert manifest.get("schema_version") == 1
    assert isinstance(manifest.get("corpus_version"), str) and manifest["corpus_version"]
    assert set(manifest.get("languages") or []) == REQUIRED_LANGUAGES
    cases = manifest.get("cases")
    assert isinstance(cases, list) and len(cases) >= 15

    bench = _import_harness()
    assert bench.REQUIRED_LANGUAGES == REQUIRED_LANGUAGES
    errors = bench.validate_corpus_manifest(manifest, corpus_dir=CORPUS_DIR)
    assert errors == [], f"Corpus validation failed: {errors}"


def test_corpus_covers_all_five_languages_including_swift_and_real_shas() -> None:
    bench = _import_harness()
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
        assert not bench.is_synthetic_sha(case["base_sha"]), f"{cid}: synthetic base_sha"
        assert not bench.is_synthetic_sha(case["head_sha"]), f"{cid}: synthetic head_sha"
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

    assert "swift" in by_lang and by_lang["swift"] == REQUIRED_CATEGORIES
    for lang, cats in by_lang.items():
        assert cats == REQUIRED_CATEGORIES, f"Language {lang} missing categories: {REQUIRED_CATEGORIES - cats}"


def test_synthetic_sequential_shas_are_rejected() -> None:
    bench = _import_harness()
    synthetic_shas = [
        "1a2b3c4d5e6f708192a3b4c5d6e7f8091a2b3c4d",
        "2b3c4d5e6f708192a3b4c5d6e7f8091a2b3c4d5e",
        "11223344556677889900aabbccddeeff00112233",
        "aabbccddeeff0011223344556677889900aabbcc",
        "0123456789abcdef0123456789abcdef01234567",
        "0000000000000000000000000000000000000001",
    ]
    for sha in synthetic_shas:
        assert bench.is_synthetic_sha(sha), f"Expected synthetic SHA to be rejected: {sha}"

    manifest = json.loads(MANIFEST_PATH.read_text(encoding="utf-8"))
    manifest["cases"][0]["base_sha"] = "1a2b3c4d5e6f708192a3b4c5d6e7f8091a2b3c4d"
    errors = bench.validate_corpus_manifest(manifest, corpus_dir=CORPUS_DIR)
    assert any("synthetic" in e.lower() for e in errors), f"Expected synthetic SHA validation error, got: {errors}"


def test_regex_fixture_replay_arm_removed_from_harness() -> None:
    bench = _import_harness()
    assert not hasattr(bench, "_DIFF_RULES"), "_DIFF_RULES regex scoring must be removed from pr_review_bench.py"
    assert not hasattr(bench, "_run_fixture_replay_arm"), "_run_fixture_replay_arm must be removed"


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
        {"file": "src/handler.py", "line": 21, "severity": "critical", "evidence_snippet": ""},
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
    assert summary["infra_failures"]["count"] == 3
    assert summary["skipped_runs"]["count"] == 1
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

    xs = [0.6, 0.8, 1.0]
    mean_val, lo, hi = bench.bootstrap_ci(xs, n_boot=2000, alpha=0.05, rng_seed=42)
    assert math.isclose(mean_val, 0.8, rel_tol=1e-9)
    assert 0.6 <= lo <= mean_val <= hi <= 1.0
    assert bench.ci_degeneracy(xs) is None
    assert math.isclose(bench.iqr(xs), 0.2, rel_tol=1e-9)

    flat = [1.0, 1.0, 1.0]
    warning = bench.ci_degeneracy(flat)
    assert warning is not None and "no observed variance" in warning

    assert math.isclose(bench.weighted_mean([0.5, 1.0], [1.0, 3.0]), 0.875, rel_tol=1e-9)

    deltas, keys = bench.aligned_deltas({0: 0.9, 1: 0.8, 2: 0.85}, {0: 0.7, 2: 0.8, 3: 0.5})
    assert keys == [0, 2]
    assert math.isclose(deltas[0], 0.2, rel_tol=1e-9)
    assert math.isclose(deltas[1], 0.05, rel_tol=1e-9)


# ---------------------------------------------------------------------------
# 5. Committed live baseline verification
# ---------------------------------------------------------------------------


def test_committed_live_baseline_exists_and_is_valid() -> None:
    assert BASELINE_SUMMARY_PATH.is_file(), f"Missing committed baseline: {BASELINE_SUMMARY_PATH}"
    assert BASELINE_RECORDS_PATH.is_file(), f"Missing committed baseline records: {BASELINE_RECORDS_PATH}"

    summary = json.loads(BASELINE_SUMMARY_PATH.read_text(encoding="utf-8"))
    records = json.loads(BASELINE_RECORDS_PATH.read_text(encoding="utf-8"))

    assert summary["execution_mode"] == "live"
    assert summary["repeats"] >= 3
    assert summary["corpus_cases"] >= 15
    assert set(summary["languages"]) == REQUIRED_LANGUAGES
    assert isinstance(records, list) and len(records) >= 15 * 3

    for arm in (*MANVI_ABLATION_ARMS, "devcouncil_prgate", "devcouncil_dcverify"):
        assert arm in summary["arms"], f"Baseline missing local arm {arm}"
    for comp in ("coderabbit", "greptile", "cursor_bugbot", "github_copilot", "graphite_reviewer"):
        assert comp in summary["arms"], f"Baseline missing competitor arm {comp}"
        assert summary["arms"][comp]["status"] == "unverified"

    # Live deterministic binaries must have verified metrics in the committed baseline
    for det_arm in ("devcouncil_prgate", "devcouncil_dcverify"):
        arm_data = summary["arms"][det_arm]
        assert arm_data["status"] == "verified", f"Expected {det_arm} to be verified in baseline"
        assert arm_data["usable_runs"] > 0
        assert "live" in arm_data["execution_modes"]
        assert "latency_p50_s" in arm_data and "latency_p95_s" in arm_data

    assert "ablation_deltas" in summary
    for key in ("devmap_lift", "devcouncil_lift", "combined_lift"):
        assert key in summary["ablation_deltas"], f"Baseline missing ablation contrast {key}"


# ---------------------------------------------------------------------------
# 6. Competitor parity matrix enforcement (dated sources for all 5 competitors)
# ---------------------------------------------------------------------------


def test_parity_doc_exists_covers_all_five_competitors_with_dated_sources() -> None:
    assert PARITY_DOC_PATH.is_file(), f"Missing parity doc: {PARITY_DOC_PATH}"
    text = PARITY_DOC_PATH.read_text(encoding="utf-8")

    for name in ["Manvi", "DevCouncil", *REQUIRED_COMPETITORS]:
        assert name in text, f"Parity doc missing reviewer: {name}"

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

    parity_tables = [
        tbl for tbl in table_blocks if any("CodeRabbit" in row for row in tbl) and any("Greptile" in row for row in tbl)
    ]
    assert parity_tables, "Could not find competitor parity Markdown table in docs/parity/pr-review.md"

    main_table = parity_tables[0]
    header_cells = [c.strip() for c in main_table[0].strip("|").split("|")]
    data_rows = main_table[2:]
    assert len(data_rows) >= 7, "Parity table must cover Manvi, DevCouncil, and all 5 competitors"

    # Must not report synthetic fixture-replay numbers in the parity table
    full_table_text = "\n".join(main_table).lower()
    assert "fixture replay" not in full_table_text, "Parity table must replace fixture-replay numbers with live metrics"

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

    citation_re = re.compile(r"(\[S\d+\]|https?://|`[^`]+\.(md|py|json)`)")
    capability_pricing_cols = {"local-model support", "egress redaction", "seat pricing"}
    benchmark_metric_cols = {"precision", "recall", "fp/pr", "severity accuracy", "wall-clock latency", "$/review"}

    competitors_seen: set[str] = set()
    for row in data_rows:
        cells = [c.strip() for c in row.strip("|").split("|")]
        assert len(cells) == len(header_cells), f"Malformed table row: {row}"
        reviewer = cells[0]
        is_competitor = any(comp in reviewer for comp in REQUIRED_COMPETITORS)
        if is_competitor:
            for comp in REQUIRED_COMPETITORS:
                if comp in reviewer:
                    competitors_seen.add(comp)

        for col_name, cell in zip(header_cells[1:], cells[1:]):
            col_lower = col_name.lower()
            if is_competitor and col_lower in capability_pricing_cols:
                # All 5 competitors (including Cursor Bugbot & Graphite Reviewer) must have dated primary sources
                assert ISO_DATE_RE.search(cell), (
                    f"Competitor capability/pricing cell missing ISO date for {reviewer} / {col_name}: {cell!r}"
                )
                assert citation_re.search(cell), (
                    f"Competitor capability/pricing cell missing source citation for {reviewer} / {col_name}: {cell!r}"
                )
                continue
            if is_competitor and col_lower in benchmark_metric_cols:
                assert "unverified" in cell.lower(), (
                    f"Unrun competitor benchmark cell must be marked unverified for {reviewer} / {col_name}: {cell!r}"
                )
                continue
            if "unverified" in cell.lower():
                continue
            assert ISO_DATE_RE.search(cell), (
                f"Verified parity cell missing ISO date (YYYY-MM-DD) for {reviewer} / {col_name}: {cell!r}"
            )
            assert citation_re.search(cell), (
                f"Verified parity cell missing source citation for {reviewer} / {col_name}: {cell!r}"
            )

    assert competitors_seen == set(REQUIRED_COMPETITORS)


# ---------------------------------------------------------------------------
# 7. End-to-end live execution & ablation harness test (isolated local git repo + stub binaries)
# ---------------------------------------------------------------------------


def _write_executable(path: Path, body: str) -> Path:
    path.write_text(body, encoding="utf-8")
    path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
    return path


def test_live_ablation_harness_worktree_isolation_and_baseline_gating(tmp_path: Path) -> None:
    """Exercise --mode live --repeats 3 end-to-end with isolated git worktrees and stub binaries."""
    # Build a real local git repository with 5 languages x 3 categories (15 real commits)
    src_repo = tmp_path / "local_oss_repo"
    src_repo.mkdir()
    git_env = {
        **os.environ,
        "GIT_AUTHOR_NAME": "Test Author",
        "GIT_AUTHOR_EMAIL": "test@example.com",
        "GIT_COMMITTER_NAME": "Test Author",
        "GIT_COMMITTER_EMAIL": "test@example.com",
    }

    def git(*args: str) -> str:
        proc = subprocess.run(
            ["git", "-C", str(src_repo), *args],
            env=git_env,
            capture_output=True,
            text=True,
            check=True,
        )
        return proc.stdout.strip()

    git("init", "-q")
    (src_repo / "README.md").write_text("# local test repo\n", encoding="utf-8")
    git("add", "README.md")
    git("commit", "-q", "-m", "initial")

    corpus_dir = tmp_path / "corpus"
    fixtures_dir = corpus_dir / "fixtures"
    fixtures_dir.mkdir(parents=True)

    ext_by_lang = {"rust": "rs", "go": "go", "typescript": "ts", "swift": "swift", "python": "py"}
    cases = []
    for lang, ext in sorted(ext_by_lang.items()):
        for cat in ("injected", "historical", "clean_control"):
            fname = f"src/{lang}_{cat}.{ext}"
            fpath = src_repo / fname
            fpath.parent.mkdir(parents=True, exist_ok=True)
            fpath.write_text(f"// base {lang} {cat}\nline2\nline3\n", encoding="utf-8")
            git("add", fname)
            git("commit", "-q", "-m", f"base {lang} {cat}")
            base_sha = git("rev-parse", "HEAD")

            if cat == "clean_control":
                fpath.write_text(f"// base {lang} {cat}\nline2\nline3\n// clean refactor\n", encoding="utf-8")
                defects = []
            else:
                fpath.write_text(
                    f"// base {lang} {cat}\nline2\nline3\nBUG_LINE_{lang}_{cat}\n",
                    encoding="utf-8",
                )
                defects = [
                    {
                        "id": f"{lang}-{cat}-d1",
                        "file": fname,
                        "start_line": 4,
                        "end_line": 4,
                        "citation": f"{fname}:4-4",
                        "bug_class": "injected_or_historical_bug",
                        "severity": "high",
                        "evidence_rationale": f"Simulated defect in {fname} for unit test validation.",
                    }
                ]
            git("add", fname)
            git("commit", "-q", "-m", f"head {lang} {cat}")
            head_sha = git("rev-parse", "HEAD")

            diff_text = git("diff", f"{base_sha}..{head_sha}") + "\n"
            diff_rel = f"fixtures/{lang}-{cat}.diff"
            (corpus_dir / diff_rel).write_text(diff_text, encoding="utf-8")
            cases.append(
                {
                    "id": f"{lang}-{cat}-01",
                    "language": lang,
                    "category": cat,
                    "repository": "local/test-repo",
                    "repo_url": str(src_repo),
                    "license": "MIT",
                    "is_public_oss": True,
                    "base_sha": base_sha,
                    "head_sha": head_sha,
                    "title": f"{lang} {cat} test PR",
                    "description": f"Local git commit for {lang} {cat}",
                    "diff_fixture": diff_rel,
                    "ground_truth_defects": defects,
                }
            )

    manifest = {
        "schema_version": 1,
        "corpus_version": "test-local-1.0.0",
        "created_date": "2026-12-16",
        "languages": sorted(REQUIRED_LANGUAGES),
        "categories": sorted(REQUIRED_CATEGORIES),
        "cases": cases,
    }
    manifest_path = corpus_dir / "manifest.json"
    manifest_path.write_text(json.dumps(manifest, indent=2), encoding="utf-8")

    # Stub binaries exercising real subprocess invocation, ablation flags, and worktree isolation
    env_log = tmp_path / "env_log.jsonl"
    manvi_stub = _write_executable(
        tmp_path / "stub_manvi.py",
        f"""#!{sys.executable}
import json, os, subprocess, sys
args = sys.argv[1:]
no_devmap = "--no-devmap" in args
no_devcouncil = "--no-devcouncil" in args
checkout = args[args.index("--checkout") + 1]
base = args[args.index("--base") + 1]
head = args[args.index("--head") + 1]
with open({str(env_log)!r}, "a", encoding="utf-8") as fh:
    fh.write(json.dumps({{
        "checkout": checkout,
        "xdg_cache": os.environ.get("XDG_CACHE_HOME", ""),
        "no_devmap": no_devmap,
        "no_devcouncil": no_devcouncil,
    }}) + "\\n")
diff = subprocess.check_output(["git", "-C", checkout, "diff", f"{{base}}..{{head}}"], text=True)
findings = []
pr_gate_findings = []
cur_file = None
for line in diff.splitlines():
    if line.startswith("+++ b/"):
        cur_file = line[6:].strip()
    elif line.startswith("+BUG_LINE_") and cur_file:
        # Full stack (+DevMap/+DevCouncil) finds all bugs; ablations drop some to produce measurable lift
        if not no_devmap:
            findings.append({{
                "id": "f1",
                "severity": "major",
                "location": f"{{cur_file}}:4",
                "quote": line[1:],
                "summary": "Detected defect with DevMap context",
            }})
        elif not no_devcouncil and "injected" in cur_file:
            pr_gate_findings.append({{
                "path": cur_file,
                "line": 4,
                "severity": "high",
                "evidence_redacted": line[1:],
                "message": "Detected by DevCouncil gate",
            }})
print(json.dumps({{
    "ok": True,
    "review_record": {{"findings": findings}},
    "pr_gate": {{"findings": pr_gate_findings}},
    "budget": {{"input_tokens": 120, "output_tokens": 30, "review_nano_usd": 5000000}},
}}))
sys.exit(10 if (findings or pr_gate_findings) else 0)
""",
    )
    devcouncil_stub = _write_executable(
        tmp_path / "stub_devcouncil.py",
        f"""#!{sys.executable}
import json, sys
print(json.dumps({{"schema": "devcouncil.pr_gate/v1", "outcome": "success", "findings": []}}))
sys.exit(0)
""",
    )
    dcverify_stub = _write_executable(
        tmp_path / "stub_dcverify.py",
        f"""#!{sys.executable}
import json, sys
_ = sys.stdin.read()
print(json.dumps({{"ok": True, "findings": []}}))
sys.exit(0)
""",
    )

    out_base = tmp_path / "run_baseline"
    cache_dir = tmp_path / "wt_cache"
    proc1 = subprocess.run(
        [
            sys.executable,
            str(HARNESS_PATH),
            "--mode",
            "live",
            "--corpus",
            str(manifest_path),
            "--repeats",
            "3",
            "--n-boot",
            "200",
            "--cache-dir",
            str(cache_dir),
            "--manvi-bin",
            str(manvi_stub),
            "--devcouncil-bin",
            str(devcouncil_stub),
            "--dcverify-bin",
            str(dcverify_stub),
            "--out",
            str(out_base),
        ],
        capture_output=True,
        text=True,
    )
    assert proc1.returncode == 0, f"Live CLI failed:\nSTDOUT:\n{proc1.stdout}\nSTDERR:\n{proc1.stderr}"

    summary = json.loads((out_base / "summary.json").read_text(encoding="utf-8"))
    assert summary["execution_mode"] == "live"
    assert summary["repeats"] == 3
    assert set(summary["languages"]) == REQUIRED_LANGUAGES

    # Verify all 4 Manvi ablation arms + 2 DevCouncil arms are verified
    for arm_name in (*MANVI_ABLATION_ARMS, "devcouncil_prgate", "devcouncil_dcverify"):
        assert arm_name in summary["arms"]
        arm_s = summary["arms"][arm_name]
        assert arm_s["status"] == "verified"
        assert arm_s["usable_runs"] == 15 * 3
        assert arm_s["execution_modes"] == ["live"]
        assert "latency_p50_s" in arm_s and "latency_p95_s" in arm_s

    # Verify ablation_deltas quantify positive DevMap lift and combined lift
    ablation = summary["ablation_deltas"]
    assert ablation["devmap_lift"]["status"] == "verified"
    assert ablation["devmap_lift"]["metrics"]["recall"]["mean"] > 0.0
    assert ablation["devcouncil_lift"]["status"] == "verified"
    assert ablation["combined_lift"]["status"] == "verified"
    assert ablation["combined_lift"]["metrics"]["recall"]["mean"] > 0.0

    # Verify per-worktree isolation: every unique checkout got its own distinct XDG_CACHE_HOME
    logged = [json.loads(line) for line in env_log.read_text(encoding="utf-8").splitlines() if line.strip()]
    cache_by_checkout: dict[str, set[str]] = {}
    checkout_by_cache: dict[str, set[str]] = {}
    for entry in logged:
        cache_by_checkout.setdefault(entry["checkout"], set()).add(entry["xdg_cache"])
        checkout_by_cache.setdefault(entry["xdg_cache"], set()).add(entry["checkout"])
    assert len(cache_by_checkout) == 15
    assert all(len(v) == 1 for v in checkout_by_cache.values()), "Worktrees must never share DevMap/XDG cache dirs"

    # Verify --baseline regression gating computes paired_deltas_vs_baseline
    out_cand = tmp_path / "run_candidate"
    proc2 = subprocess.run(
        [
            sys.executable,
            str(HARNESS_PATH),
            "--mode",
            "live",
            "--corpus",
            str(manifest_path),
            "--repeats",
            "3",
            "--n-boot",
            "200",
            "--cache-dir",
            str(cache_dir),
            "--manvi-bin",
            str(manvi_stub),
            "--devcouncil-bin",
            str(devcouncil_stub),
            "--dcverify-bin",
            str(dcverify_stub),
            "--baseline",
            str(out_base / "summary.json"),
            "--out",
            str(out_cand),
        ],
        capture_output=True,
        text=True,
    )
    assert proc2.returncode == 0, f"Baseline gating run failed:\n{proc2.stderr}"
    cand_summary = json.loads((out_cand / "summary.json").read_text(encoding="utf-8"))
    assert "manvi_work_review_pr" in cand_summary["paired_deltas_vs_baseline"]
    assert cand_summary["paired_deltas_vs_baseline"]["manvi_work_review_pr"]["recall"]["paired_repeats"] == [0, 1, 2]
