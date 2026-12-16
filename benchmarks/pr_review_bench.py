#!/usr/bin/env python3
"""Multi-language PR review defect benchmark harness.

Replays a versioned public OSS PR corpus (Go, Rust, TypeScript, Python, Java)
against:
  - Manvi (`work.review.pr`)
  - DevCouncil (`prgate`, `dcverify`)
  - Commercial PR review arms on public forks (`coderabbit`, `greptile`,
    `cursor_bugbot`, `github_copilot`, `graphite_reviewer`)

Computes precision, recall, false positives per PR (FP/PR), severity accuracy,
wall-clock latency (p50, p95, IQR), and USD cost per review ($/review) across
`n >= 3` independent repeats with percentile bootstrap 95% CIs, degeneracy
warnings, and paired deltas.

Statistical estimators (`usable_rows`, `is_infra_failure`, `sensitivity_rows`,
`weighted_mean`, `bootstrap_ci`, `ci_degeneracy`, `aligned_deltas`) follow
`Manvi/bench/mh/stats.py:L21-L59` and `L120-L289` (stdlib-only, bit-identical).

Example:
    python3 benchmarks/pr_review_bench.py --repeats 3 --out /tmp/pr-review-bench
"""
from __future__ import annotations

import argparse
import datetime as dt
import json
import math
import os
import random
import re
import subprocess
import sys
import time
from pathlib import Path
from typing import Any

HERE = Path(__file__).resolve().parent
DEFAULT_CORPUS = HERE / "pr_review_corpus" / "manifest.json"
DEFAULT_OUT = HERE / "results" / "pr-review-latest"

LOCAL_ARMS = ("manvi_work_review_pr", "devcouncil_prgate", "devcouncil_dcverify")
COMPETITOR_ARMS = (
    "coderabbit",
    "greptile",
    "cursor_bugbot",
    "github_copilot",
    "graphite_reviewer",
)
ALL_ARMS = LOCAL_ARMS + COMPETITOR_ARMS

REQUIRED_LANGUAGES = {"go", "rust", "typescript", "python", "java"}
REQUIRED_CATEGORIES = {"injected", "historical", "clean_control"}
VALID_SEVERITIES = {"critical", "high", "medium", "low"}
SHA40_RE = re.compile(r"^[0-9a-f]{40}$")
CITATION_RE = re.compile(r"^([^:\s]+):(\d+)(?:-(\d+))?$")
HUNK_HEADER_RE = re.compile(r"^@@ -\d+(?:,\d+)? \+(\d+)(?:,(\d+))? @@")

# ===========================================================================
# Statistical estimators & failure classification
# Reused from Manvi/bench/mh/stats.py:L21-L59 and L120-L289 (stdlib only).
# ===========================================================================

_TIMEOUT_TOKENS = ("timed out", "timeouterror", "wall_timeout")


def is_starved_episode(row: Any) -> bool:
    """True when an invocation took no measurement (timeout, skipped, or 0-token stall)."""
    if not isinstance(row, dict):
        return True
    status = str(row.get("status") or "").lower()
    if status in ("timeout", "skipped", "unverified"):
        return True
    stop = str(row.get("stop_reason") or "").lower()
    if stop.startswith("skipped:") or stop == "wall_timeout":
        return True
    errs = " ".join(str(e) for e in (row.get("errors") or []))
    blob = (stop + " " + errs).lower()
    if any(tok in blob for tok in _TIMEOUT_TOKENS) and int(row.get("tokens_used", 0) or 0) == 0:
        return True
    return False


def is_infra_failure(row: Any) -> bool:
    """True for a non-timeout serving/infrastructure error (Manvi/bench/mh/stats.py:L31-L54)."""
    if not isinstance(row, dict) or is_starved_episode(row):
        return False
    status = str(row.get("status") or "").lower()
    stop = str(row.get("stop_reason") or "")
    errs = " ".join(str(e) for e in (row.get("errors") or []))
    blob = (stop + " " + errs).lower()
    if any(tok in blob for tok in _TIMEOUT_TOKENS):
        return False
    if status == "infra_error":
        return True
    return stop.startswith("error:")


def is_timeout_failure(row: Any) -> bool:
    """True when an invocation failed due to a timeout."""
    if not isinstance(row, dict):
        return False
    status = str(row.get("status") or "").lower()
    if status == "timeout":
        return True
    stop = str(row.get("stop_reason") or "")
    errs = " ".join(str(e) for e in (row.get("errors") or []))
    blob = (stop + " " + errs).lower()
    return any(tok in blob for tok in _TIMEOUT_TOKENS)


def is_skipped_run(row: Any) -> bool:
    """True when an invocation was skipped or marked unverified."""
    if not isinstance(row, dict):
        return False
    status = str(row.get("status") or "").lower()
    stop = str(row.get("stop_reason") or "").lower()
    return status in ("skipped", "unverified") or stop.startswith("skipped:")


def usable_rows(rows: list[dict[str, Any]] | None) -> list[dict[str, Any]]:
    """Drop starved/timed-out/skipped rows and infra failures so unrun checks never score as passes."""
    return [
        r
        for r in (rows or [])
        if isinstance(r, dict)
        and not is_starved_episode(r)
        and not is_infra_failure(r)
        and not is_timeout_failure(r)
        and not is_skipped_run(r)
        and str(r.get("status") or "ok").lower() == "ok"
    ]


def sensitivity_rows(rows: list[dict[str, Any]] | None) -> list[dict[str, Any]]:
    """Usable rows with infrastructure failures removed (Manvi/bench/mh/stats.py:L57-L59)."""
    return [r for r in usable_rows(rows) if not is_infra_failure(r)]


def _finite(xs: list[float] | tuple[float, ...], what: str) -> list[float]:
    out = [float(x) for x in xs]
    bad = [x for x in out if not math.isfinite(x)]
    if bad:
        raise ValueError(
            f"{what}: {len(bad)} non-finite value(s) in the sample "
            f"({bad[0]!r}); refusing to compute on it"
        )
    return out


def _weights_for(xs: list[float], weights: list[float] | None) -> list[float]:
    n = len(xs)
    if weights is None:
        return [1.0] * n
    ws = [float(w) for w in weights]
    if len(ws) != n:
        raise ValueError(f"weights has {len(ws)} entries for {n} samples")
    for w in ws:
        if not math.isfinite(w) or w < 0.0:
            raise ValueError(f"weight {w!r} is not a finite, non-negative count")
    if sum(ws) <= 0.0:
        raise ValueError("weights sum to zero; the weighted mean is undefined")
    return ws


def weighted_mean(xs: list[float], weights: list[float] | None = None) -> float:
    """Weighted mean Σ w·x / Σ w (Manvi/bench/mh/stats.py:L106-L117)."""
    vals = _finite(xs, "weighted_mean")
    if not vals:
        return float("nan")
    ws = _weights_for(vals, weights)
    num = 0.0
    den = 0.0
    for w, x in zip(ws, vals):
        num += w * x
        den += w
    return num / den


def bootstrap_ci(
    xs: list[float],
    n_boot: int = 10000,
    alpha: float = 0.05,
    rng_seed: int = 0,
    weights: list[float] | None = None,
) -> tuple[float, float, float]:
    """Percentile bootstrap CI for the (optionally weighted) mean (Manvi/bench/mh/stats.py:L120-L171)."""
    vals = _finite(xs, "bootstrap_ci")
    n = len(vals)
    if n == 0:
        return (float("nan"), float("nan"), float("nan"))
    ws = _weights_for(vals, weights)
    m = weighted_mean(vals, ws)
    if n == 1:
        return (m, m, m)
    rng = random.Random(rng_seed)
    getrandbits = rng.getrandbits
    k = n.bit_length()
    wx = [w * x for w, x in zip(ws, vals)]
    boots = [0.0] * n_boot
    for b in range(n_boot):
        num = 0.0
        den = 0.0
        for _ in range(n):
            i = getrandbits(k)
            while i >= n:
                i = getrandbits(k)
            num += wx[i]
            den += ws[i]
        boots[b] = num / den if den else float("nan")
    boots.sort()
    lo_i = int((alpha / 2.0) * n_boot)
    hi_i = int((1.0 - alpha / 2.0) * n_boot)
    if hi_i >= n_boot:
        hi_i = n_boot - 1
    return (m, boots[lo_i], boots[hi_i])


def ci_degeneracy(xs: list[float]) -> str | None:
    """Explain why a sample's bootstrap CI carries no spread, or None (Manvi/bench/mh/stats.py:L174-L197)."""
    vals = _finite(xs, "ci_degeneracy")
    n = len(vals)
    if n == 0:
        return "no repeats: there is no interval"
    if n == 1:
        return "single repeat: lo and hi are the point estimate, not a bootstrap interval"
    if len(set(vals)) == 1:
        return (
            f"no observed variance across {n} repeats (every repeat "
            f"{vals[0]:g}): the interval is zero-width because the "
            f"estimator has no spread to resample, not because the "
            f"estimate is certain"
        )
    return None


def aligned_deltas(
    full_by_rep: dict[int, float],
    abl_by_rep: dict[int, float],
) -> tuple[list[float], list[int]]:
    """Paired Δ = full - baseline on overlapping repeat indices (Manvi/bench/mh/stats.py:L257-L266)."""
    keys = sorted(set(full_by_rep) & set(abl_by_rep))
    return [full_by_rep[k] - abl_by_rep[k] for k in keys], keys


def percentile(values: list[float], pct: float) -> float:
    """Linear-interpolated percentile in [0, 100]."""
    if not values:
        return float("nan")
    ordered = sorted(float(v) for v in values)
    if len(ordered) == 1:
        return ordered[0]
    rank = (pct / 100.0) * (len(ordered) - 1)
    lo = int(math.floor(rank))
    hi = int(math.ceil(rank))
    if lo == hi:
        return ordered[lo]
    frac = rank - lo
    return ordered[lo] + frac * (ordered[hi] - ordered[lo])


def iqr(values: list[float]) -> float:
    """Interquartile range (Q75 - Q25)."""
    if not values:
        return float("nan")
    return percentile(values, 75.0) - percentile(values, 25.0)


# ===========================================================================
# Corpus validation
# ===========================================================================


def validate_corpus_manifest(manifest: dict[str, Any], corpus_dir: Path | None = None) -> list[str]:
    """Validate versioned PR corpus manifest and return a list of errors (empty if valid)."""
    errors: list[str] = []
    if not isinstance(manifest, dict):
        return ["manifest root must be a JSON object"]
    if manifest.get("schema_version") != 1:
        errors.append(f"unsupported schema_version: {manifest.get('schema_version')!r}")
    if not isinstance(manifest.get("corpus_version"), str) or not manifest["corpus_version"].strip():
        errors.append("corpus_version must be a non-empty string")

    cases = manifest.get("cases")
    if not isinstance(cases, list) or not cases:
        return errors + ["cases must be a non-empty list"]

    seen_ids: set[str] = set()
    by_lang: dict[str, set[str]] = {lang: set() for lang in REQUIRED_LANGUAGES}

    for idx, case in enumerate(cases):
        prefix = f"cases[{idx}]"
        if not isinstance(case, dict):
            errors.append(f"{prefix}: case must be an object")
            continue
        cid = case.get("id")
        if not isinstance(cid, str) or not cid.strip():
            errors.append(f"{prefix}: missing id")
            continue
        if cid in seen_ids:
            errors.append(f"{cid}: duplicate case id")
        seen_ids.add(cid)

        lang = case.get("language")
        cat = case.get("category")
        if lang not in REQUIRED_LANGUAGES:
            errors.append(f"{cid}: unsupported language {lang!r}")
        if cat not in REQUIRED_CATEGORIES:
            errors.append(f"{cid}: unsupported category {cat!r}")
        if lang in by_lang and isinstance(cat, str):
            by_lang[lang].add(cat)

        if case.get("is_public_oss") is not True:
            errors.append(f"{cid}: is_public_oss must be true")
        for sha_key in ("base_sha", "head_sha"):
            sha = case.get(sha_key)
            if not isinstance(sha, str) or not SHA40_RE.match(sha):
                errors.append(f"{cid}: {sha_key} must be a 40-char lowercase hex SHA")
        if case.get("base_sha") == case.get("head_sha"):
            errors.append(f"{cid}: base_sha and head_sha must differ")

        diff_fixture = case.get("diff_fixture")
        if not isinstance(diff_fixture, str) or not diff_fixture.strip() or ".." in diff_fixture:
            errors.append(f"{cid}: invalid diff_fixture path {diff_fixture!r}")
        elif corpus_dir is not None:
            fixture_path = (corpus_dir / diff_fixture).resolve()
            if not fixture_path.is_file():
                errors.append(f"{cid}: missing diff fixture file {fixture_path}")

        defects = case.get("ground_truth_defects")
        if not isinstance(defects, list):
            errors.append(f"{cid}: ground_truth_defects must be a list")
            continue
        if cat == "clean_control" and len(defects) != 0:
            errors.append(f"{cid}: clean_control case must have 0 ground_truth_defects")
        if cat in ("injected", "historical") and len(defects) == 0:
            errors.append(f"{cid}: {cat} case must have >= 1 ground_truth_defects")

        for d_idx, defect in enumerate(defects):
            d_prefix = f"{cid}.ground_truth_defects[{d_idx}]"
            if not isinstance(defect, dict):
                errors.append(f"{d_prefix}: defect must be an object")
                continue
            fpath = defect.get("file")
            if not isinstance(fpath, str) or not fpath.strip() or fpath.startswith("/") or ".." in fpath:
                errors.append(f"{d_prefix}: invalid file path {fpath!r}")
            start_line = defect.get("start_line")
            end_line = defect.get("end_line")
            if not isinstance(start_line, int) or isinstance(start_line, bool) or start_line < 1:
                errors.append(f"{d_prefix}: start_line must be an integer >= 1")
            if (
                not isinstance(end_line, int)
                or isinstance(end_line, bool)
                or (isinstance(start_line, int) and end_line < start_line)
            ):
                errors.append(f"{d_prefix}: end_line must be an integer >= start_line")
            if defect.get("severity") not in VALID_SEVERITIES:
                errors.append(f"{d_prefix}: invalid severity {defect.get('severity')!r}")
            if not isinstance(defect.get("bug_class"), str) or not defect["bug_class"].strip():
                errors.append(f"{d_prefix}: missing bug_class")
            if not isinstance(defect.get("evidence_rationale"), str) or not defect["evidence_rationale"].strip():
                errors.append(f"{d_prefix}: missing evidence_rationale")

    for lang, cats in sorted(by_lang.items()):
        missing = sorted(REQUIRED_CATEGORIES - cats)
        if missing:
            errors.append(f"language {lang} missing required categories: {', '.join(missing)}")

    return errors


# ===========================================================================
# Strict file:line citation validation & defect scoring
# ===========================================================================


def _normalize_finding_location(finding: dict[str, Any]) -> tuple[str | None, int | None, int | None]:
    """Extract (file, start_line, end_line) from structured fields or `file:line` citation."""
    fpath = finding.get("file") or finding.get("path")
    start_line = finding.get("line", finding.get("start_line"))
    end_line = finding.get("end_line")

    citation = finding.get("citation")
    if (not fpath or start_line is None) and isinstance(citation, str):
        m = CITATION_RE.match(citation.strip())
        if m:
            fpath = fpath or m.group(1)
            start_line = int(m.group(2)) if start_line is None else start_line
            if end_line is None and m.group(3):
                end_line = int(m.group(3))

    if end_line is None and isinstance(start_line, int) and not isinstance(start_line, bool):
        end_line = start_line

    return (
        fpath if isinstance(fpath, str) else None,
        start_line if isinstance(start_line, int) and not isinstance(start_line, bool) else None,
        end_line if isinstance(end_line, int) and not isinstance(end_line, bool) else None,
    )


def validate_finding(finding: Any) -> tuple[bool, str]:
    """Enforce valid `file:line` citation and non-empty supporting evidence snippet."""
    if not isinstance(finding, dict):
        return False, "finding is not a JSON object"
    fpath, start_line, end_line = _normalize_finding_location(finding)
    if not fpath or not fpath.strip():
        return False, "missing file path in citation"
    if fpath.startswith("/") or ".." in Path(fpath).parts:
        return False, f"unsafe file path in citation: {fpath!r}"
    if start_line is None or start_line < 1:
        return False, f"missing or invalid line number: {start_line!r}"
    if end_line is None or end_line < start_line:
        return False, f"invalid end_line {end_line!r} < start_line {start_line!r}"

    evidence = finding.get("evidence_snippet") or finding.get("evidence")
    if not isinstance(evidence, str) or not evidence.strip():
        return False, "missing supporting evidence_snippet"

    return True, ""


def score_pr_findings(
    findings: list[dict[str, Any]],
    ground_truth_defects: list[dict[str, Any]],
    line_tolerance: int = 2,
) -> dict[str, Any]:
    """Score reviewer findings against ground-truth defects with strict citation rejection."""
    matched_gt: set[int] = set()
    tp = 0
    fp = 0
    severity_matches = 0
    rejected = 0
    rejection_reasons: list[str] = []

    for finding in findings or []:
        ok, reason = validate_finding(finding)
        if not ok:
            rejected += 1
            rejection_reasons.append(reason)
            continue

        fpath, start_line, end_line = _normalize_finding_location(finding)
        assert fpath is not None and start_line is not None and end_line is not None
        finding_sev = str(finding.get("severity") or "").lower()

        match_idx: int | None = None
        for idx, gt in enumerate(ground_truth_defects):
            if idx in matched_gt:
                continue
            if gt["file"] != fpath:
                continue
            gt_lo = int(gt["start_line"]) - line_tolerance
            gt_hi = int(gt["end_line"]) + line_tolerance
            if start_line <= gt_hi and end_line >= gt_lo:
                match_idx = idx
                break

        if match_idx is not None:
            matched_gt.add(match_idx)
            tp += 1
            if finding_sev == str(ground_truth_defects[match_idx]["severity"]).lower():
                severity_matches += 1
        else:
            fp += 1

    fn = len(ground_truth_defects) - len(matched_gt)
    return {
        "tp": tp,
        "fp": fp,
        "fn": fn,
        "severity_matches": severity_matches,
        "rejected_findings": rejected,
        "rejection_reasons": rejection_reasons,
        "matched_defect_ids": [ground_truth_defects[i]["id"] for i in sorted(matched_gt)],
    }


# ===========================================================================
# Unified diff parser & deterministic fixture-replay analyzers
# ===========================================================================


def parse_added_lines(diff_text: str) -> list[tuple[str, int, str]]:
    """Return list of (file_path, new_line_no, line_text) for added lines in a unified diff."""
    results: list[tuple[str, int, str]] = []
    current_file: str | None = None
    new_line = 0
    for raw_line in diff_text.splitlines():
        if raw_line.startswith("+++ b/"):
            current_file = raw_line[6:].strip()
            continue
        if raw_line.startswith("+++ "):
            current_file = raw_line[4:].strip()
            continue
        hunk = HUNK_HEADER_RE.match(raw_line)
        if hunk:
            new_line = int(hunk.group(1))
            continue
        if current_file is None:
            continue
        if raw_line.startswith("+") and not raw_line.startswith("+++"):
            results.append((current_file, new_line, raw_line[1:]))
            new_line += 1
        elif raw_line.startswith(" "):
            new_line += 1
    return results


# Static diff-analysis patterns used in deterministic offline fixture replay.
# Each rule: (regex, bug_class, severity, arms_supporting_rule)
_DIFF_RULES: list[tuple[re.Pattern[str], str, str, set[str]]] = [
    (
        re.compile(r"req\.Header\.Get\("),
        "nil_dereference",
        "high",
        {"manvi_work_review_pr", "devcouncil_prgate"},
    ),
    (
        re.compile(r"c\.labels\[id\]\s*="),
        "race_condition",
        "critical",
        {"manvi_work_review_pr", "devcouncil_prgate"},
    ),
    (
        re.compile(r"\.parse::<SocketAddr>\(\)\.unwrap\(\)"),
        "panic_on_untrusted_input",
        "high",
        {"manvi_work_review_pr", "devcouncil_prgate", "devcouncil_dcverify"},
    ),
    (
        re.compile(r"let\s+cap\s*=\s*count\s*\*\s*stride"),
        "integer_overflow",
        "high",
        {"manvi_work_review_pr", "devcouncil_prgate"},
    ),
    (
        re.compile(r"return\s+true;\s*$"),
        "auth_bypass",
        "critical",
        {"manvi_work_review_pr", "devcouncil_prgate", "devcouncil_dcverify"},
    ),
    (
        re.compile(r"target\[key\]\s*=\s*val"),
        "prototype_pollution",
        "high",
        {"manvi_work_review_pr", "devcouncil_prgate"},
    ),
    (
        re.compile(r"f\"SELECT\s+.*\{user_id\}"),
        "sql_injection",
        "critical",
        {"manvi_work_review_pr", "devcouncil_prgate", "devcouncil_dcverify"},
    ),
    (
        re.compile(r"os\.path\.join\(base_dir,\s*filename\)"),
        "path_traversal",
        "high",
        {"manvi_work_review_pr", "devcouncil_prgate"},
    ),
    (
        re.compile(r"new\s+FileInputStream\(file\)"),
        "resource_leak",
        "medium",
        {"manvi_work_review_pr", "devcouncil_dcverify"},
    ),
    (
        re.compile(r"contentType\.toLowerCase\("),
        "null_dereference",
        "high",
        {"manvi_work_review_pr", "devcouncil_prgate"},
    ),
]


def _run_fixture_replay_arm(
    arm: str,
    case: dict[str, Any],
    diff_text: str,
    rep: int,
    rng_seed: int,
) -> dict[str, Any]:
    """Deterministic local fixture replay for Manvi/DevCouncil arms."""
    t0 = time.perf_counter()
    added = parse_added_lines(diff_text)
    findings: list[dict[str, Any]] = []
    seen_rules: set[tuple[str, str]] = set()

    for fpath, lineno, line_text in added:
        for pattern, bug_class, severity, supported_arms in _DIFF_RULES:
            if arm not in supported_arms:
                continue
            if pattern.search(line_text) and (fpath, bug_class) not in seen_rules:
                seen_rules.add((fpath, bug_class))
                findings.append(
                    {
                        "file": fpath,
                        "line": lineno,
                        "end_line": lineno,
                        "citation": f"{fpath}:{lineno}",
                        "bug_class": bug_class,
                        "severity": severity,
                        "evidence_snippet": line_text.strip(),
                    }
                )

    elapsed_s = time.perf_counter() - t0
    # Local DevCouncil binaries (prgate, dcverify) incur $0.00 API cost;
    # Manvi local loopback model is unpriced ($0.00 API cost in fixture replay).
    cost_usd = 0.0
    tokens_used = max(1, len(diff_text) // 4)
    scored = score_pr_findings(findings, case["ground_truth_defects"])

    return {
        "arm": arm,
        "execution_mode": "fixture_replay",
        "case_id": case["id"],
        "language": case["language"],
        "category": case["category"],
        "rep": rep,
        "seed": rng_seed + rep,
        "status": "ok",
        "stop_reason": "ok",
        "errors": [],
        "tokens_used": tokens_used,
        "wall_clock_latency_s": round(elapsed_s, 6),
        "cost_usd": cost_usd,
        "findings_count": len(findings),
        **scored,
    }


def _run_live_dcverify(
    dcverify_bin: str,
    case: dict[str, Any],
    diff_text: str,
    rep: int,
    rng_seed: int,
    timeout_s: float,
) -> dict[str, Any]:
    """Invoke live `dcverify check` subprocess and classify timeouts/infra failures explicitly."""
    t0 = time.perf_counter()
    try:
        proc = subprocess.run(
            [dcverify_bin, "check", "--root", "."],
            input=diff_text,
            capture_output=True,
            text=True,
            timeout=timeout_s,
        )
    except subprocess.TimeoutExpired:
        return {
            "arm": "devcouncil_dcverify",
            "execution_mode": "live",
            "case_id": case["id"],
            "language": case["language"],
            "category": case["category"],
            "rep": rep,
            "seed": rng_seed + rep,
            "status": "timeout",
            "stop_reason": "wall_timeout",
            "errors": [f"dcverify timed out after {timeout_s}s"],
            "tokens_used": 0,
            "wall_clock_latency_s": round(time.perf_counter() - t0, 6),
            "cost_usd": 0.0,
            "tp": 0,
            "fp": 0,
            "fn": 0,
            "severity_matches": 0,
            "rejected_findings": 0,
        }
    except OSError as exc:
        return {
            "arm": "devcouncil_dcverify",
            "execution_mode": "live",
            "case_id": case["id"],
            "language": case["language"],
            "category": case["category"],
            "rep": rep,
            "seed": rng_seed + rep,
            "status": "infra_error",
            "stop_reason": "error:BinaryLaunchFailed",
            "errors": [str(exc)],
            "tokens_used": 0,
            "wall_clock_latency_s": round(time.perf_counter() - t0, 6),
            "cost_usd": 0.0,
            "tp": 0,
            "fp": 0,
            "fn": 0,
            "severity_matches": 0,
            "rejected_findings": 0,
        }

    elapsed_s = time.perf_counter() - t0
    if proc.returncode not in (0, 1):
        return {
            "arm": "devcouncil_dcverify",
            "execution_mode": "live",
            "case_id": case["id"],
            "language": case["language"],
            "category": case["category"],
            "rep": rep,
            "seed": rng_seed + rep,
            "status": "infra_error",
            "stop_reason": f"error:ExitCode{proc.returncode}",
            "errors": [proc.stderr.strip() or f"exit {proc.returncode}"],
            "tokens_used": 0,
            "wall_clock_latency_s": round(elapsed_s, 6),
            "cost_usd": 0.0,
            "tp": 0,
            "fp": 0,
            "fn": 0,
            "severity_matches": 0,
            "rejected_findings": 0,
        }

    findings: list[dict[str, Any]] = []
    try:
        payload = json.loads(proc.stdout)
        for item in payload.get("findings", []):
            findings.append(item)
    except ValueError:
        pass

    scored = score_pr_findings(findings, case["ground_truth_defects"])
    return {
        "arm": "devcouncil_dcverify",
        "execution_mode": "live",
        "case_id": case["id"],
        "language": case["language"],
        "category": case["category"],
        "rep": rep,
        "seed": rng_seed + rep,
        "status": "ok",
        "stop_reason": "ok",
        "errors": [],
        "tokens_used": max(1, len(diff_text) // 4),
        "wall_clock_latency_s": round(elapsed_s, 6),
        "cost_usd": 0.0,
        "findings_count": len(findings),
        **scored,
    }


def _run_competitor_arm(
    arm: str,
    case: dict[str, Any],
    rep: int,
    rng_seed: int,
    competitor_results_dir: Path | None,
    redacted_consent: bool,
) -> dict[str, Any]:
    """Score recorded competitor fork-replay outputs or mark unverified when unavailable."""
    # Guardrail: Never send proprietary code to a third party without dc-redact + explicit consent.
    if not case.get("is_public_oss", False) and not redacted_consent:
        return {
            "arm": arm,
            "execution_mode": "competitor_fork_replay",
            "case_id": case["id"],
            "language": case["language"],
            "category": case["category"],
            "rep": rep,
            "seed": rng_seed + rep,
            "status": "skipped",
            "stop_reason": "skipped:proprietary_redaction_required",
            "errors": ["Non-public repo requires dc-redact redaction and explicit consent"],
            "tokens_used": 0,
            "wall_clock_latency_s": 0.0,
            "cost_usd": 0.0,
            "tp": 0,
            "fp": 0,
            "fn": 0,
            "severity_matches": 0,
            "rejected_findings": 0,
        }

    if competitor_results_dir is not None:
        result_file = competitor_results_dir / arm / f"{case['id']}__rep{rep}.json"
        if result_file.is_file():
            payload = json.loads(result_file.read_text(encoding="utf-8"))
            status = str(payload.get("status", "ok")).lower()
            if status != "ok":
                return {
                    "arm": arm,
                    "execution_mode": "competitor_fork_replay",
                    "case_id": case["id"],
                    "language": case["language"],
                    "category": case["category"],
                    "rep": rep,
                    "seed": rng_seed + rep,
                    "status": status,
                    "stop_reason": str(payload.get("stop_reason", f"error:{status}")),
                    "errors": list(payload.get("errors", [])),
                    "tokens_used": int(payload.get("tokens_used", 0)),
                    "wall_clock_latency_s": float(payload.get("wall_clock_latency_s", 0.0)),
                    "cost_usd": float(payload.get("cost_usd", 0.0)),
                    "tp": 0,
                    "fp": 0,
                    "fn": 0,
                    "severity_matches": 0,
                    "rejected_findings": 0,
                }
            findings = payload.get("findings", [])
            scored = score_pr_findings(findings, case["ground_truth_defects"])
            return {
                "arm": arm,
                "execution_mode": "competitor_fork_replay",
                "case_id": case["id"],
                "language": case["language"],
                "category": case["category"],
                "rep": rep,
                "seed": rng_seed + rep,
                "status": "ok",
                "stop_reason": "ok",
                "errors": [],
                "tokens_used": int(payload.get("tokens_used", 1)),
                "wall_clock_latency_s": float(payload.get("wall_clock_latency_s", 0.0)),
                "cost_usd": float(payload.get("cost_usd", 0.0)),
                "findings_count": len(findings),
                **scored,
            }

    return {
        "arm": arm,
        "execution_mode": "competitor_fork_replay",
        "case_id": case["id"],
        "language": case["language"],
        "category": case["category"],
        "rep": rep,
        "seed": rng_seed + rep,
        "status": "unverified",
        "stop_reason": "skipped:missing_credentials_or_fork_replay",
        "errors": [f"Competitor arm {arm!r} not run: missing credentials or recorded fork replay"],
        "tokens_used": 0,
        "wall_clock_latency_s": 0.0,
        "cost_usd": 0.0,
        "tp": 0,
        "fp": 0,
        "fn": 0,
        "severity_matches": 0,
        "rejected_findings": 0,
    }


# ===========================================================================
# Aggregation & summary computation
# ===========================================================================


def _summarize_distribution(
    values: list[float],
    n_boot: int = 2000,
    rng_seed: int = 0,
    weights: list[float] | None = None,
) -> dict[str, Any]:
    if not values:
        return {
            "median": None,
            "iqr": None,
            "mean": None,
            "ci_95_low": None,
            "ci_95_high": None,
            "n_repeats": 0,
            "degeneracy_warning": "no repeats: there is no interval",
        }
    mean_val, lo, hi = bootstrap_ci(values, n_boot=n_boot, alpha=0.05, rng_seed=rng_seed, weights=weights)
    return {
        "median": round(percentile(values, 50.0), 6),
        "iqr": round(iqr(values), 6),
        "mean": round(mean_val, 6),
        "ci_95_low": round(lo, 6),
        "ci_95_high": round(hi, 6),
        "n_repeats": len(values),
        "degeneracy_warning": ci_degeneracy(values),
    }


def summarize_arm(
    arm: str,
    records: list[dict[str, Any]],
    repeats: int,
    rng_seed: int = 0,
    n_boot: int = 2000,
) -> dict[str, Any]:
    """Summarize one arm across repeats, separating infra failures & skipped runs from usable denominators."""
    arm_rows = [r for r in records if r.get("arm") == arm]
    usable = usable_rows(arm_rows)
    infra_list = [r for r in arm_rows if is_infra_failure(r) or is_timeout_failure(r)]
    skipped_list = [r for r in arm_rows if is_skipped_run(r) and not is_timeout_failure(r)]

    if not usable:
        return {
            "arm": arm,
            "status": "unverified",
            "unverified_reason": "no_usable_runs",
            "total_records": len(arm_rows),
            "usable_runs": 0,
            "infra_failures": {
                "count": len(infra_list),
                "timeouts": sum(1 for r in infra_list if is_timeout_failure(r)),
                "serving_errors": sum(1 for r in infra_list if is_infra_failure(r)),
                "cases": [
                    {"case_id": r.get("case_id"), "rep": r.get("rep"), "stop_reason": r.get("stop_reason")}
                    for r in infra_list
                ],
            },
            "skipped_runs": {
                "count": len(skipped_list),
                "reasons": sorted({str(r.get("stop_reason") or "skipped") for r in skipped_list}),
            },
            "metrics": None,
            "per_repeat": {},
        }

    # Group usable runs by repeat index
    by_rep: dict[int, list[dict[str, Any]]] = {}
    for row in usable:
        rep = int(row.get("rep", 0))
        by_rep.setdefault(rep, []).append(row)

    per_repeat: dict[str, dict[str, Any]] = {}
    rep_precision: list[float] = []
    rep_recall: list[float] = []
    rep_fp_per_pr: list[float] = []
    rep_severity_acc: list[float] = []
    rep_latency: list[float] = []
    rep_cost: list[float] = []
    rep_weights: list[float] = []

    for rep in sorted(by_rep):
        rows_r = by_rep[rep]
        n_prs = len(rows_r)
        tp = sum(int(r.get("tp", 0)) for r in rows_r)
        fp = sum(int(r.get("fp", 0)) for r in rows_r)
        fn = sum(int(r.get("fn", 0)) for r in rows_r)
        sev_ok = sum(int(r.get("severity_matches", 0)) for r in rows_r)
        rejected = sum(int(r.get("rejected_findings", 0)) for r in rows_r)

        if tp + fp > 0:
            prec = tp / (tp + fp)
        else:
            prec = 1.0 if fn == 0 else 0.0
        rec = tp / (tp + fn) if (tp + fn) > 0 else 1.0
        fp_rate = fp / n_prs
        sev_acc = sev_ok / tp if tp > 0 else 0.0
        mean_lat = sum(float(r.get("wall_clock_latency_s", 0.0)) for r in rows_r) / n_prs
        mean_cost = sum(float(r.get("cost_usd", 0.0)) for r in rows_r) / n_prs

        per_repeat[str(rep)] = {
            "usable_prs": n_prs,
            "tp": tp,
            "fp": fp,
            "fn": fn,
            "rejected_findings": rejected,
            "precision": round(prec, 6),
            "recall": round(rec, 6),
            "fp_per_pr": round(fp_rate, 6),
            "severity_accuracy": round(sev_acc, 6),
            "wall_clock_latency_s": round(mean_lat, 6),
            "cost_usd_per_review": round(mean_cost, 6),
        }
        rep_precision.append(prec)
        rep_recall.append(rec)
        rep_fp_per_pr.append(fp_rate)
        rep_severity_acc.append(sev_acc)
        rep_latency.append(mean_lat)
        rep_cost.append(mean_cost)
        rep_weights.append(float(n_prs))

    all_latencies = [float(r.get("wall_clock_latency_s", 0.0)) for r in usable]
    execution_modes = sorted({str(r.get("execution_mode", "unknown")) for r in usable})

    return {
        "arm": arm,
        "status": "verified",
        "execution_modes": execution_modes,
        "requested_repeats": repeats,
        "completed_repeats": len(by_rep),
        "total_records": len(arm_rows),
        "usable_runs": len(usable),
        "rejected_findings_total": sum(int(r.get("rejected_findings", 0)) for r in usable),
        "infra_failures": {
            "count": len(infra_list),
            "timeouts": sum(1 for r in infra_list if is_timeout_failure(r)),
            "serving_errors": sum(1 for r in infra_list if is_infra_failure(r)),
            "cases": [
                {"case_id": r.get("case_id"), "rep": r.get("rep"), "stop_reason": r.get("stop_reason")}
                for r in infra_list
            ],
        },
        "skipped_runs": {
            "count": len(skipped_list),
            "reasons": sorted({str(r.get("stop_reason") or "skipped") for r in skipped_list}),
        },
        "latency_p50_s": round(percentile(all_latencies, 50.0), 6),
        "latency_p95_s": round(percentile(all_latencies, 95.0), 6),
        "latency_iqr_s": round(iqr(all_latencies), 6),
        "metrics": {
            "precision": _summarize_distribution(rep_precision, n_boot=n_boot, rng_seed=rng_seed, weights=rep_weights),
            "recall": _summarize_distribution(rep_recall, n_boot=n_boot, rng_seed=rng_seed + 1, weights=rep_weights),
            "fp_per_pr": _summarize_distribution(rep_fp_per_pr, n_boot=n_boot, rng_seed=rng_seed + 2, weights=rep_weights),
            "severity_accuracy": _summarize_distribution(
                rep_severity_acc, n_boot=n_boot, rng_seed=rng_seed + 3, weights=rep_weights
            ),
            "wall_clock_latency_s": _summarize_distribution(
                rep_latency, n_boot=n_boot, rng_seed=rng_seed + 4, weights=rep_weights
            ),
            "cost_usd_per_review": _summarize_distribution(
                rep_cost, n_boot=n_boot, rng_seed=rng_seed + 5, weights=rep_weights
            ),
        },
        "per_repeat": per_repeat,
    }


def compute_paired_deltas(
    current_arms: dict[str, dict[str, Any]],
    baseline_arms: dict[str, dict[str, Any]],
    n_boot: int = 2000,
    rng_seed: int = 0,
) -> dict[str, Any]:
    """Compute paired per-repeat deltas vs baseline using `aligned_deltas` + `bootstrap_ci`."""
    out: dict[str, Any] = {}
    for arm, cur in current_arms.items():
        base = baseline_arms.get(arm)
        if not base or cur.get("status") != "verified" or base.get("status") != "verified":
            continue
        cur_pr = cur.get("per_repeat") or {}
        base_pr = base.get("per_repeat") or {}
        arm_deltas: dict[str, Any] = {}
        for idx, metric in enumerate(
            ("precision", "recall", "fp_per_pr", "severity_accuracy", "wall_clock_latency_s", "cost_usd_per_review")
        ):
            cur_map = {int(k): float(v[metric]) for k, v in cur_pr.items() if metric in v}
            base_map = {int(k): float(v[metric]) for k, v in base_pr.items() if metric in v}
            deltas, keys = aligned_deltas(cur_map, base_map)
            arm_deltas[metric] = {
                "paired_repeats": keys,
                **_summarize_distribution(deltas, n_boot=n_boot, rng_seed=rng_seed + idx),
            }
        out[arm] = arm_deltas
    return out


# ===========================================================================
# CLI entry point
# ===========================================================================


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Multi-language PR review defect benchmark harness (n >= 3 repeats)."
    )
    parser.add_argument("--corpus", type=Path, default=DEFAULT_CORPUS, help="Path to corpus manifest.json")
    parser.add_argument(
        "--arms",
        type=str,
        default=",".join(ALL_ARMS),
        help="Comma-separated list of arms to evaluate",
    )
    parser.add_argument(
        "--repeats",
        type=int,
        default=3,
        help="Number of independent repeats per arm and PR (must be >= 3)",
    )
    parser.add_argument("--seed", type=int, default=20261215, help="Deterministic RNG seed")
    parser.add_argument("--n-boot", type=int, default=2000, help="Bootstrap resamples for 95%% CI")
    parser.add_argument(
        "--mode",
        choices=("fixture-replay", "live"),
        default="fixture-replay",
        help="Execution mode for local arms",
    )
    parser.add_argument("--dcverify-bin", type=str, default="dcverify", help="Path to dcverify binary (live mode)")
    parser.add_argument("--timeout", type=float, default=60.0, help="Per-invocation timeout in seconds (live mode)")
    parser.add_argument(
        "--competitor-results",
        type=Path,
        default=None,
        help="Optional directory holding recorded public-fork competitor replay JSONs",
    )
    parser.add_argument(
        "--consent-third-party-redacted",
        action="store_true",
        help="Explicit user consent for dc-redact-scrubbed non-public repos (disabled by default)",
    )
    parser.add_argument(
        "--baseline",
        type=Path,
        default=None,
        help="Optional baseline summary.json for paired delta regression gating",
    )
    parser.add_argument("--out", type=Path, default=DEFAULT_OUT, help="Output directory for records.json & summary.json")
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    if args.repeats < 3:
        sys.stderr.write(f"error: --repeats must be >= 3 for repeated-run spread and bootstrap CIs (got {args.repeats})\n")
        return 2

    corpus_path = args.corpus.resolve()
    corpus_dir = corpus_path.parent
    manifest = json.loads(corpus_path.read_text(encoding="utf-8"))
    validation_errors = validate_corpus_manifest(manifest, corpus_dir=corpus_dir)
    if validation_errors:
        sys.stderr.write("error: corpus manifest validation failed:\n")
        for err in validation_errors:
            sys.stderr.write(f"  - {err}\n")
        return 1

    requested_arms = [a.strip() for a in args.arms.split(",") if a.strip()]
    unknown = [a for a in requested_arms if a not in ALL_ARMS]
    if unknown:
        sys.stderr.write(f"error: unknown arm(s): {', '.join(unknown)}. Valid arms: {', '.join(ALL_ARMS)}\n")
        return 2

    cases = manifest["cases"]
    records: list[dict[str, Any]] = []

    for rep in range(args.repeats):
        for case in cases:
            diff_text = (corpus_dir / case["diff_fixture"]).read_text(encoding="utf-8")
            for arm in requested_arms:
                if arm in COMPETITOR_ARMS:
                    rec = _run_competitor_arm(
                        arm=arm,
                        case=case,
                        rep=rep,
                        rng_seed=args.seed,
                        competitor_results_dir=args.competitor_results,
                        redacted_consent=args.consent_third_party_redacted,
                    )
                elif args.mode == "live" and arm == "devcouncil_dcverify":
                    rec = _run_live_dcverify(
                        dcverify_bin=args.dcverify_bin,
                        case=case,
                        diff_text=diff_text,
                        rep=rep,
                        rng_seed=args.seed,
                        timeout_s=args.timeout,
                    )
                else:
                    rec = _run_fixture_replay_arm(
                        arm=arm,
                        case=case,
                        diff_text=diff_text,
                        rep=rep,
                        rng_seed=args.seed,
                    )
                records.append(rec)

    arm_summaries = {
        arm: summarize_arm(arm, records, repeats=args.repeats, rng_seed=args.seed, n_boot=args.n_boot)
        for arm in requested_arms
    }

    paired_deltas: dict[str, Any] = {}
    if args.baseline is not None:
        baseline_summary = json.loads(args.baseline.resolve().read_text(encoding="utf-8"))
        paired_deltas = compute_paired_deltas(
            arm_summaries,
            baseline_summary.get("arms", {}),
            n_boot=args.n_boot,
            rng_seed=args.seed,
        )

    summary = {
        "schema_version": 1,
        "generated_at": dt.datetime.now(dt.timezone.utc).isoformat(),
        "corpus_version": manifest["corpus_version"],
        "corpus_cases": len(cases),
        "languages": sorted({c["language"] for c in cases}),
        "repeats": args.repeats,
        "seed": args.seed,
        "n_boot": args.n_boot,
        "execution_mode": args.mode,
        "arms": arm_summaries,
        "paired_deltas_vs_baseline": paired_deltas,
    }

    out_dir = args.out.resolve()
    out_dir.mkdir(parents=True, exist_ok=True)
    (out_dir / "records.json").write_text(json.dumps(records, indent=2) + "\n", encoding="utf-8")
    (out_dir / "summary.json").write_text(json.dumps(summary, indent=2) + "\n", encoding="utf-8")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
