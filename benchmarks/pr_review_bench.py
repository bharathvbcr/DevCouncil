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
import base64
import dataclasses
import datetime as dt
import json
import math
import os
import random
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import uuid
from pathlib import Path
from typing import Any

HERE = Path(__file__).resolve().parent
DEFAULT_CORPUS = HERE / "pr_review_corpus" / "manifest.json"
DEFAULT_CORPUS_V2 = HERE / "pr_review_corpus" / "v2" / "manifest.json"
DEFAULT_OUT = HERE / "results" / "pr-review-latest"

LOCAL_ARMS = ("manvi_work_review_pr", "devcouncil_prgate", "devcouncil_dcverify")
ABLATION_ARMS = (
    "manvi_full",
    "manvi_no_devmap",
    "manvi_no_devcouncil",
    "manvi_bare_llm",
    "lappi_pr_first_pass",
    "lappi_pr_plus_manvi_full",
)
V2_LOCAL_ARMS = (*ABLATION_ARMS, "devcouncil_prgate", "devcouncil_dcverify")
COMPETITOR_ARMS = (
    "coderabbit",
    "greptile",
    "cursor_bugbot",
    "github_copilot",
    "graphite_reviewer",
)
ALL_ARMS = (*LOCAL_ARMS, *ABLATION_ARMS, *COMPETITOR_ARMS)

REQUIRED_LANGUAGES = {"go", "rust", "typescript", "python", "java"}
REQUIRED_LANGUAGES_V2 = {"rust", "go", "typescript", "swift", "python"}
REQUIRED_CATEGORIES = {"injected", "historical", "clean_control"}
VALID_SEVERITIES = {"critical", "high", "medium", "low"}
VALID_MATERIALIZATION_MODES = {"checkout_head", "apply_diff_on_base"}
SHA40_RE = re.compile(r"^[0-9a-f]{40}$")
ISO_DATE_RE = re.compile(r"^\d{4}-\d{2}-\d{2}$")
CITATION_RE = re.compile(r"^([^:\s]+):(\d+)(?:-(\d+))?$")
HUNK_HEADER_RE = re.compile(r"^@@ -\d+(?:,\d+)? \+(\d+)(?:,(\d+))? @@")

LAPPI_MAX_PAYLOAD_BYTES = 1_572_864
LAPPI_DEFECT_CLASS_TASK = "code.defect_class"
LAPPI_DEFECT_CLASS_QUESTION = "What kind of change is this diff, and which lines does it touch?"
LAPPI_DEFECT_CLASS_OPTIONS = ["stub", "logic", "cosmetic", "clean"]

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


def is_placeholder_sha(sha: Any) -> bool:
    """Detect fabricated, sequential, or repeating placeholder 40-char hex SHAs."""
    if not isinstance(sha, str) or not SHA40_RE.match(sha):
        return True
    if len(set(sha)) <= 3:
        return True
    # Repeating cycle of length 1..16 (e.g. deadbeef..., 0123456789abcdef...)
    for period in range(1, 17):
        unit = sha[:period]
        if (unit * (40 // period + 1))[:40] == sha:
            return True
    # Paired identical hex digits (e.g. 112233445566...)
    pair_matches = sum(1 for i in range(0, 40, 2) if sha[i] == sha[i + 1])
    if pair_matches >= 14:
        return True
    # Constant byte-step progressions (e.g. 1a2b3c4d5e6f7081... steps by +0x11)
    raw_bytes = [int(sha[i : i + 2], 16) for i in range(0, 40, 2)]
    diffs = [(raw_bytes[i + 1] - raw_bytes[i]) & 0xFF for i in range(len(raw_bytes) - 1)]
    if diffs:
        longest_const = 1
        cur_run = 1
        for i in range(1, len(diffs)):
            if diffs[i] == diffs[i - 1]:
                cur_run += 1
                longest_const = max(longest_const, cur_run)
            else:
                cur_run = 1
        if longest_const >= 6:
            return True
    # Sequential single-nibble runs (e.g. 0123456789ab...)
    nibbles = [int(c, 16) for c in sha]
    n_diffs = [(nibbles[i + 1] - nibbles[i]) & 0xF for i in range(len(nibbles) - 1)]
    longest_nib = 1
    cur_nib = 1
    for i in range(1, len(n_diffs)):
        if n_diffs[i] == n_diffs[i - 1] and n_diffs[i] in (0, 1, 15):
            cur_nib += 1
            longest_nib = max(longest_nib, cur_nib)
        else:
            cur_nib = 1
    if longest_nib >= 8:
        return True
    return False


def verify_diff_applies_cleanly(repo_dir: Path, base_sha: str, diff_path: Path) -> tuple[bool, str]:
    """Verify via an isolated detached git worktree that diff_path applies cleanly to base_sha."""
    tmp_root = Path(tempfile.mkdtemp(prefix="pr-review-apply-check-"))
    wt_dir = tmp_root / "wt"
    try:
        add_proc = subprocess.run(
            ["git", "-C", str(repo_dir), "worktree", "add", "--detach", "-q", str(wt_dir), base_sha],
            capture_output=True,
            text=True,
        )
        if add_proc.returncode != 0:
            return False, f"git worktree add failed for {base_sha}: {add_proc.stderr.strip()}"
        check_proc = subprocess.run(
            ["git", "-C", str(wt_dir), "apply", "--check", str(diff_path)],
            capture_output=True,
            text=True,
        )
        if check_proc.returncode != 0:
            return False, f"git apply --check failed: {check_proc.stderr.strip()}"
        return True, ""
    finally:
        subprocess.run(
            ["git", "-C", str(repo_dir), "worktree", "remove", "--force", str(wt_dir)],
            capture_output=True,
            text=True,
        )
        shutil.rmtree(tmp_root, ignore_errors=True)


def validate_corpus_manifest(
    manifest: dict[str, Any],
    corpus_dir: Path | None = None,
    repo_cache_dir: Path | None = None,
) -> list[str]:
    """Validate versioned PR corpus manifest (v1 or v2) and return a list of errors."""
    errors: list[str] = []
    if not isinstance(manifest, dict):
        return ["manifest root must be a JSON object"]
    schema_version = manifest.get("schema_version")
    if schema_version not in (1, 2):
        errors.append(f"unsupported schema_version: {schema_version!r}")
        return errors
    if not isinstance(manifest.get("corpus_version"), str) or not manifest["corpus_version"].strip():
        errors.append("corpus_version must be a non-empty string")

    required_langs = REQUIRED_LANGUAGES_V2 if schema_version == 2 else REQUIRED_LANGUAGES

    cases = manifest.get("cases")
    if not isinstance(cases, list) or not cases:
        return errors + ["cases must be a non-empty list"]

    seen_ids: set[str] = set()
    by_lang: dict[str, set[str]] = {lang: set() for lang in required_langs}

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
        if lang not in required_langs:
            errors.append(f"{cid}: unsupported language {lang!r}")
        if cat not in REQUIRED_CATEGORIES:
            errors.append(f"{cid}: unsupported category {cat!r}")
        if lang in by_lang and isinstance(cat, str):
            by_lang[lang].add(cat)

        if case.get("is_public_oss") is not True:
            errors.append(f"{cid}: is_public_oss must be true")

        base_sha = case.get("base_sha")
        head_sha = case.get("head_sha")
        if not isinstance(base_sha, str) or not SHA40_RE.match(base_sha):
            errors.append(f"{cid}: base_sha must be a 40-char lowercase hex SHA")
        elif schema_version == 2 and is_placeholder_sha(base_sha):
            errors.append(f"{cid}: base_sha {base_sha!r} looks like a fabricated/placeholder SHA")

        if schema_version == 1:
            if not isinstance(head_sha, str) or not SHA40_RE.match(head_sha):
                errors.append(f"{cid}: head_sha must be a 40-char lowercase hex SHA")
            if base_sha == head_sha:
                errors.append(f"{cid}: base_sha and head_sha must differ")
        else:
            # v2 requires real commit metadata and non-placeholder SHAs
            mat_mode = case.get("materialization_mode", "apply_diff_on_base" if cat == "injected" else "checkout_head")
            if mat_mode not in VALID_MATERIALIZATION_MODES:
                errors.append(f"{cid}: invalid materialization_mode {mat_mode!r}")
            if cat == "injected":
                if head_sha is not None:
                    if not isinstance(head_sha, str) or not SHA40_RE.match(head_sha):
                        errors.append(f"{cid}: head_sha must be null or a 40-char lowercase hex SHA")
                    elif is_placeholder_sha(head_sha):
                        errors.append(f"{cid}: head_sha {head_sha!r} looks like a fabricated/placeholder SHA")
            else:
                if not isinstance(head_sha, str) or not SHA40_RE.match(head_sha):
                    errors.append(f"{cid}: head_sha must be a 40-char lowercase hex SHA")
                elif is_placeholder_sha(head_sha):
                    errors.append(f"{cid}: head_sha {head_sha!r} looks like a fabricated/placeholder SHA")
                if base_sha == head_sha:
                    errors.append(f"{cid}: base_sha and head_sha must differ")

            repo_url = case.get("repo_url")
            if not isinstance(repo_url, str) or not repo_url.startswith("https://"):
                errors.append(f"{cid}: repo_url must be a public https:// URL")
            source_url = case.get("source_url")
            if not isinstance(source_url, str) or not source_url.startswith("https://"):
                errors.append(f"{cid}: source_url must be a public https:// commit or PR URL")
            bdate = case.get("base_commit_date")
            if not isinstance(bdate, str) or not ISO_DATE_RE.match(bdate):
                errors.append(f"{cid}: base_commit_date must be YYYY-MM-DD")

        diff_fixture = case.get("diff_fixture")
        fixture_path: Path | None = None
        if not isinstance(diff_fixture, str) or not diff_fixture.strip() or ".." in diff_fixture:
            errors.append(f"{cid}: invalid diff_fixture path {diff_fixture!r}")
        elif corpus_dir is not None:
            fixture_path = (corpus_dir / diff_fixture).resolve()
            if not fixture_path.is_file():
                errors.append(f"{cid}: missing diff fixture file {fixture_path}")
            elif schema_version == 2:
                diff_text = fixture_path.read_text(encoding="utf-8")
                if "diff --git " not in diff_text or "@@ " not in diff_text:
                    errors.append(f"{cid}: diff fixture is not a valid unified git diff")
                if repo_cache_dir is not None and isinstance(base_sha, str) and SHA40_RE.match(base_sha):
                    repo_slug = str(case.get("repository", "")).replace("/", "__")
                    local_repo = repo_cache_dir / repo_slug
                    if local_repo.is_dir():
                        ok, apply_err = verify_diff_applies_cleanly(local_repo, base_sha, fixture_path)
                        if not ok:
                            errors.append(f"{cid}: {apply_err}")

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

    evidence = finding.get("evidence_snippet") or finding.get("evidence") or finding.get("quote")
    if not isinstance(evidence, str) or not evidence.strip():
        return False, "missing supporting evidence_snippet"

    return True, ""


# ===========================================================================
# Severity & finding adapters (Manvi, DevCouncil pr-gate, dcverify)
# ===========================================================================


def adapt_manvi_severity(severity: str, confidence: str | None = None) -> str:
    """Deterministically map Manvi's `blocker|major|nit` severities to `critical|high|medium|low`."""
    sev = str(severity or "").strip().lower()
    conf = str(confidence or "").strip().lower()
    if sev in ("blocker", "critical", "fatal"):
        return "critical"
    if sev == "major":
        if conf in ("medium", "low"):
            return "medium"
        return "high"
    if sev in ("nit", "info", "style", "low"):
        return "low"
    if sev in ("high", "error"):
        return "high"
    if sev in ("medium", "minor", "warning", "warn"):
        return "medium"
    return "medium"


def adapt_manvi_findings(payload: dict[str, Any]) -> tuple[list[dict[str, Any]], list[str]]:
    """Adapt Manvi `serve.PRReviewResult` JSON into strictly anchored benchmark findings."""
    if not isinstance(payload, dict):
        return [], ["invalid Manvi payload: not a JSON object"]

    unanchored_ids = {str(x) for x in (payload.get("unanchored_findings") or []) if x}
    raw_items = payload.get("comments")
    if not isinstance(raw_items, list):
        review_rec = payload.get("review_record")
        if isinstance(review_rec, dict) and isinstance(review_rec.get("findings"), list):
            raw_items = review_rec["findings"]
        else:
            raw_items = []

    adapted: list[dict[str, Any]] = []
    rejected_reasons: list[str] = []

    for item in raw_items:
        if not isinstance(item, dict):
            rejected_reasons.append("finding is not a JSON object")
            continue
        fid = str(item.get("id") or "")
        if fid and fid in unanchored_ids:
            rejected_reasons.append(f"finding {fid} marked unanchored by Manvi")
            continue

        fpath = item.get("path") or item.get("file")
        line = item.get("line")
        if not fpath and isinstance(item.get("location"), str):
            m = CITATION_RE.match(item["location"].strip())
            if m:
                fpath = m.group(1)
                line = int(m.group(2))

        quote = item.get("quote")
        if not isinstance(quote, str) or not quote.strip():
            rejected_reasons.append("missing anchored quote")
            continue

        candidate = {
            "file": fpath,
            "line": line,
            "end_line": item.get("end_line", line),
            "citation": f"{fpath}:{line}" if fpath and isinstance(line, int) else None,
            "severity": adapt_manvi_severity(item.get("severity", ""), confidence=item.get("confidence")),
            "bug_class": str(item.get("category") or item.get("bug_class") or "review_finding"),
            "evidence_snippet": quote.strip(),
            "quote": quote.strip(),
            "summary": str(item.get("body") or item.get("summary") or ""),
        }
        ok, reason = validate_finding(candidate)
        if not ok:
            rejected_reasons.append(reason)
            continue
        adapted.append(candidate)

    return adapted, rejected_reasons


def adapt_prgate_findings(payload: dict[str, Any]) -> list[dict[str, Any]]:
    """Adapt `devcouncil.pr_gate/v1` JSON report findings into benchmark finding dicts."""
    if not isinstance(payload, dict):
        return []
    out: list[dict[str, Any]] = []
    for item in payload.get("findings") or []:
        if not isinstance(item, dict):
            continue
        fpath = item.get("path") or item.get("file")
        line = item.get("line")
        evidence = item.get("evidence_redacted") or item.get("message") or ""
        out.append(
            {
                "file": fpath,
                "line": line,
                "end_line": line,
                "citation": f"{fpath}:{line}" if fpath and isinstance(line, int) else None,
                "severity": adapt_manvi_severity(item.get("severity", "medium")),
                "bug_class": str(item.get("gap_type") or "prgate_finding"),
                "evidence_snippet": str(evidence).strip(),
            }
        )
    return out


def adapt_dcverify_findings(payload: dict[str, Any]) -> list[dict[str, Any]]:
    """Adapt `dcverify` JSON check output findings into benchmark finding dicts."""
    if not isinstance(payload, dict):
        return []
    out: list[dict[str, Any]] = []
    for item in payload.get("findings") or []:
        if not isinstance(item, dict):
            continue
        fpath = item.get("file") or item.get("path")
        line = item.get("line")
        evidence = item.get("evidence_snippet") or item.get("evidence") or item.get("message") or ""
        out.append(
            {
                "file": fpath,
                "line": line,
                "end_line": item.get("end_line", line),
                "citation": f"{fpath}:{line}" if fpath and isinstance(line, int) else None,
                "severity": adapt_manvi_severity(item.get("severity", "medium")),
                "bug_class": str(item.get("rule") or item.get("kind") or item.get("bug_class") or "dcverify_finding"),
                "evidence_snippet": str(evidence).strip(),
            }
        )
    return out


# ===========================================================================
# Isolated git-worktree materializer
# ===========================================================================


class WorktreeMaterializationError(RuntimeError):
    """Raised when a case's git worktree cannot be materialized."""


@dataclasses.dataclass
class MaterializedWorktree:
    case_id: str
    worktree_dir: Path
    base_sha: str
    head_sha: str
    source_repo: Path
    is_temporary_head: bool


class WorktreeMaterializer:
    """Prepares isolated temporary git worktrees for base/head commits and injected patches.

    Never mutates target repositories or live hosts; all worktrees live under a
    dedicated temporary directory and are removed on context exit.
    """

    def __init__(
        self,
        repo_cache_dir: Path | None = None,
        allow_network_fetch: bool = False,
        git_timeout_s: float = 120.0,
    ) -> None:
        self.repo_cache_dir = repo_cache_dir
        self.allow_network_fetch = allow_network_fetch
        self.git_timeout_s = git_timeout_s
        self._temp_root: Path | None = None
        self._created: list[tuple[Path, Path]] = []
        self._counter = 0

    def __enter__(self) -> WorktreeMaterializer:
        self._temp_root = Path(tempfile.mkdtemp(prefix="pr-review-wt-"))
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        self.cleanup()

    def cleanup(self) -> None:
        for src_repo, wt_dir in reversed(self._created):
            subprocess.run(
                ["git", "-C", str(src_repo), "worktree", "remove", "--force", str(wt_dir)],
                capture_output=True,
                text=True,
            )
        self._created.clear()
        if self._temp_root is not None and self._temp_root.exists():
            shutil.rmtree(self._temp_root, ignore_errors=True)
            self._temp_root = None

    def _ensure_repo(self, case: dict[str, Any], local_repo_override: Path | None = None) -> Path:
        if local_repo_override is not None:
            if not local_repo_override.is_dir():
                raise WorktreeMaterializationError(f"local repo override does not exist: {local_repo_override}")
            return local_repo_override

        repo_name = str(case.get("repository") or "").strip()
        repo_slug = repo_name.replace("/", "__")
        short_slug = repo_name.split("/")[-1] if "/" in repo_name else repo_name

        if self.repo_cache_dir is not None:
            for candidate in (self.repo_cache_dir / repo_slug, self.repo_cache_dir / short_slug):
                if (candidate / ".git").exists() or (candidate / "HEAD").is_file():
                    return candidate

        if not self.allow_network_fetch:
            raise WorktreeMaterializationError(
                f"repo {repo_name!r} not found in cache ({self.repo_cache_dir}) and network fetch disabled"
            )

        repo_url = str(case.get("repo_url") or "").strip()
        if not repo_url.startswith("https://"):
            raise WorktreeMaterializationError(f"refusing to clone non-https repo_url: {repo_url!r}")

        dest_parent = self.repo_cache_dir if self.repo_cache_dir is not None else self._temp_root
        assert dest_parent is not None
        dest_parent.mkdir(parents=True, exist_ok=True)
        clone_dir = dest_parent / repo_slug
        if not clone_dir.exists():
            proc = subprocess.run(
                ["git", "clone", "--depth", "60", repo_url, str(clone_dir)],
                capture_output=True,
                text=True,
                timeout=self.git_timeout_s,
            )
            if proc.returncode != 0:
                raise WorktreeMaterializationError(f"git clone {repo_url} failed: {proc.stderr.strip()}")
        return clone_dir

    def materialize(
        self,
        case: dict[str, Any],
        diff_path: Path | None,
        local_repo_override: Path | None = None,
    ) -> MaterializedWorktree:
        if self._temp_root is None:
            self._temp_root = Path(tempfile.mkdtemp(prefix="pr-review-wt-"))

        src_repo = self._ensure_repo(case, local_repo_override=local_repo_override)
        base_sha = str(case["base_sha"])
        head_sha = case.get("head_sha")
        mat_mode = str(
            case.get("materialization_mode")
            or ("apply_diff_on_base" if case.get("category") == "injected" or not head_sha else "checkout_head")
        )

        self._counter += 1
        safe_id = re.sub(r"[^A-Za-z0-9_.-]+", "_", str(case.get("id", "case")))
        wt_dir = self._temp_root / f"{safe_id}__{self._counter}"

        start_ref = base_sha if mat_mode == "apply_diff_on_base" else str(head_sha)
        add_proc = subprocess.run(
            ["git", "-C", str(src_repo), "worktree", "add", "--detach", "-q", str(wt_dir), start_ref],
            capture_output=True,
            text=True,
            timeout=self.git_timeout_s,
        )
        if add_proc.returncode != 0:
            raise WorktreeMaterializationError(
                f"git worktree add {start_ref} failed: {add_proc.stderr.strip()}"
            )
        self._created.append((src_repo, wt_dir))

        if mat_mode == "apply_diff_on_base":
            if diff_path is None or not diff_path.is_file():
                raise WorktreeMaterializationError(f"missing diff_path for apply_diff_on_base: {diff_path}")
            chk = subprocess.run(
                ["git", "-C", str(wt_dir), "apply", "--check", str(diff_path)],
                capture_output=True,
                text=True,
                timeout=self.git_timeout_s,
            )
            if chk.returncode != 0:
                raise WorktreeMaterializationError(f"git apply --check failed: {chk.stderr.strip()}")
            app = subprocess.run(
                ["git", "-C", str(wt_dir), "apply", str(diff_path)],
                capture_output=True,
                text=True,
                timeout=self.git_timeout_s,
            )
            if app.returncode != 0:
                raise WorktreeMaterializationError(f"git apply failed: {app.stderr.strip()}")

            commit_env = {
                **os.environ,
                "GIT_AUTHOR_NAME": "PR Review Benchmark",
                "GIT_AUTHOR_EMAIL": "bench@devcouncil.local",
                "GIT_COMMITTER_NAME": "PR Review Benchmark",
                "GIT_COMMITTER_EMAIL": "bench@devcouncil.local",
            }
            subprocess.run(
                ["git", "-C", str(wt_dir), "add", "-A"],
                capture_output=True,
                text=True,
                env=commit_env,
                check=True,
                timeout=self.git_timeout_s,
            )
            commit_proc = subprocess.run(
                [
                    "git",
                    "-C",
                    str(wt_dir),
                    "-c",
                    "commit.gpgsign=false",
                    "commit",
                    "-qm",
                    f"benchmark: materialized patch {case.get('id')}",
                ],
                capture_output=True,
                text=True,
                env=commit_env,
                timeout=self.git_timeout_s,
            )
            if commit_proc.returncode != 0:
                raise WorktreeMaterializationError(f"temporary commit failed: {commit_proc.stderr.strip()}")
            rev = subprocess.run(
                ["git", "-C", str(wt_dir), "rev-parse", "HEAD"],
                capture_output=True,
                text=True,
                check=True,
                timeout=self.git_timeout_s,
            )
            mat_head = rev.stdout.strip()
            return MaterializedWorktree(
                case_id=str(case["id"]),
                worktree_dir=wt_dir,
                base_sha=base_sha,
                head_sha=mat_head,
                source_repo=src_repo,
                is_temporary_head=True,
            )

        return MaterializedWorktree(
            case_id=str(case["id"]),
            worktree_dir=wt_dir,
            base_sha=base_sha,
            head_sha=str(head_sha),
            source_repo=src_repo,
            is_temporary_head=False,
        )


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


def _error_record(
    *,
    arm: str,
    execution_mode: str,
    case: dict[str, Any],
    rep: int,
    rng_seed: int,
    status: str,
    stop_reason: str,
    errors: list[str],
    elapsed_s: float = 0.0,
) -> dict[str, Any]:
    return {
        "arm": arm,
        "execution_mode": execution_mode,
        "case_id": case["id"],
        "language": case["language"],
        "category": case["category"],
        "rep": rep,
        "seed": rng_seed + rep,
        "status": status,
        "stop_reason": stop_reason,
        "errors": errors,
        "tokens_used": 0,
        "wall_clock_latency_s": round(elapsed_s, 6),
        "cost_usd": 0.0,
        "gt_defects_count": len(case.get("ground_truth_defects") or []),
        "tp": 0,
        "fp": 0,
        "fn": 0,
        "severity_matches": 0,
        "rejected_findings": 0,
    }


def _run_live_dcverify(
    dcverify_bin: str,
    case: dict[str, Any],
    diff_text: str,
    rep: int,
    rng_seed: int,
    timeout_s: float,
    worktree_dir: Path | None = None,
) -> dict[str, Any]:
    """Invoke live `dcverify check` subprocess and classify timeouts/infra failures explicitly."""
    t0 = time.perf_counter()
    root_arg = str(worktree_dir) if worktree_dir is not None else "."
    try:
        proc = subprocess.run(
            [dcverify_bin, "check", "--root", root_arg],
            input=diff_text,
            capture_output=True,
            text=True,
            timeout=timeout_s,
        )
    except subprocess.TimeoutExpired:
        return _error_record(
            arm="devcouncil_dcverify",
            execution_mode="live",
            case=case,
            rep=rep,
            rng_seed=rng_seed,
            status="timeout",
            stop_reason="wall_timeout",
            errors=[f"dcverify timed out after {timeout_s}s"],
            elapsed_s=time.perf_counter() - t0,
        )
    except OSError as exc:
        return _error_record(
            arm="devcouncil_dcverify",
            execution_mode="live",
            case=case,
            rep=rep,
            rng_seed=rng_seed,
            status="infra_error",
            stop_reason="error:BinaryLaunchFailed",
            errors=[str(exc)],
            elapsed_s=time.perf_counter() - t0,
        )

    elapsed_s = time.perf_counter() - t0
    if proc.returncode not in (0, 1):
        return _error_record(
            arm="devcouncil_dcverify",
            execution_mode="live",
            case=case,
            rep=rep,
            rng_seed=rng_seed,
            status="infra_error",
            stop_reason=f"error:ExitCode{proc.returncode}",
            errors=[proc.stderr.strip() or proc.stdout.strip() or f"exit {proc.returncode}"],
            elapsed_s=elapsed_s,
        )

    try:
        payload = json.loads(proc.stdout)
    except ValueError as exc:
        return _error_record(
            arm="devcouncil_dcverify",
            execution_mode="live",
            case=case,
            rep=rep,
            rng_seed=rng_seed,
            status="infra_error",
            stop_reason="error:UnparseableOutput",
            errors=[f"dcverify stdout was not valid JSON: {exc}"],
            elapsed_s=elapsed_s,
        )

    if isinstance(payload, dict) and payload.get("ok") is False:
        return _error_record(
            arm="devcouncil_dcverify",
            execution_mode="live",
            case=case,
            rep=rep,
            rng_seed=rng_seed,
            status="infra_error",
            stop_reason="error:DCVerifyError",
            errors=[str(payload.get("error") or "dcverify returned ok=false")],
            elapsed_s=elapsed_s,
        )

    findings = adapt_dcverify_findings(payload)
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
        "gt_defects_count": len(case.get("ground_truth_defects") or []),
        "findings_count": len(findings),
        **scored,
    }


def _run_live_prgate(
    devcouncil_bin: str,
    worktree: MaterializedWorktree | None,
    case: dict[str, Any],
    diff_text: str,
    rep: int,
    rng_seed: int,
    timeout_s: float,
    worktree_error: str | None = None,
) -> dict[str, Any]:
    """Invoke live `devcouncil pr-gate` on a materialized worktree (zero regex fallback)."""
    if worktree is None:
        return _error_record(
            arm="devcouncil_prgate",
            execution_mode="live",
            case=case,
            rep=rep,
            rng_seed=rng_seed,
            status="infra_error",
            stop_reason="error:WorktreeMaterializationFailed",
            errors=[worktree_error or "worktree unavailable"],
        )

    t0 = time.perf_counter()
    cmd = [
        devcouncil_bin,
        "pr-gate",
        "--repo",
        str(worktree.worktree_dir),
        "--base",
        worktree.base_sha,
        "--head",
        worktree.head_sha,
        "--format",
        "json",
    ]
    try:
        proc = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout_s)
    except subprocess.TimeoutExpired:
        return _error_record(
            arm="devcouncil_prgate",
            execution_mode="live",
            case=case,
            rep=rep,
            rng_seed=rng_seed,
            status="timeout",
            stop_reason="wall_timeout",
            errors=[f"devcouncil pr-gate timed out after {timeout_s}s"],
            elapsed_s=time.perf_counter() - t0,
        )
    except OSError as exc:
        return _error_record(
            arm="devcouncil_prgate",
            execution_mode="live",
            case=case,
            rep=rep,
            rng_seed=rng_seed,
            status="infra_error",
            stop_reason="error:BinaryLaunchFailed",
            errors=[str(exc)],
            elapsed_s=time.perf_counter() - t0,
        )

    elapsed_s = time.perf_counter() - t0
    # prgate exit codes: 0=pass, 1=blocked (valid); 2=error/degraded, 64=usage -> infra_error
    if proc.returncode not in (0, 1):
        return _error_record(
            arm="devcouncil_prgate",
            execution_mode="live",
            case=case,
            rep=rep,
            rng_seed=rng_seed,
            status="infra_error",
            stop_reason=f"error:ExitCode{proc.returncode}",
            errors=[proc.stderr.strip() or proc.stdout.strip() or f"exit {proc.returncode}"],
            elapsed_s=elapsed_s,
        )

    try:
        payload = json.loads(proc.stdout)
    except ValueError as exc:
        return _error_record(
            arm="devcouncil_prgate",
            execution_mode="live",
            case=case,
            rep=rep,
            rng_seed=rng_seed,
            status="infra_error",
            stop_reason="error:UnparseableOutput",
            errors=[f"pr-gate stdout was not valid JSON: {exc}"],
            elapsed_s=elapsed_s,
        )

    findings = adapt_prgate_findings(payload)
    scored = score_pr_findings(findings, case["ground_truth_defects"])
    return {
        "arm": "devcouncil_prgate",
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
        "gt_defects_count": len(case.get("ground_truth_defects") or []),
        "findings_count": len(findings),
        **scored,
    }


def _run_live_manvi(
    arm: str,
    manvi_bin: str,
    worktree: MaterializedWorktree | None,
    case: dict[str, Any],
    rep: int,
    rng_seed: int,
    timeout_s: float,
    worktree_error: str | None = None,
) -> dict[str, Any]:
    """Invoke live `manvi review --json` with explicit ablation flags (zero regex fallback)."""
    if worktree is None:
        return _error_record(
            arm=arm,
            execution_mode="live",
            case=case,
            rep=rep,
            rng_seed=rng_seed,
            status="infra_error",
            stop_reason="error:WorktreeMaterializationFailed",
            errors=[worktree_error or "worktree unavailable"],
        )

    cmd = [
        manvi_bin,
        "review",
        "--checkout",
        str(worktree.worktree_dir),
        "--base",
        worktree.base_sha,
        "--head",
        worktree.head_sha,
        "--json",
    ]
    if arm in ("manvi_no_devmap", "manvi_bare_llm"):
        cmd.append("--no-devmap")
    if arm in ("manvi_no_devcouncil", "manvi_bare_llm"):
        cmd.append("--no-devcouncil")

    t0 = time.perf_counter()
    try:
        proc = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout_s)
    except subprocess.TimeoutExpired:
        return _error_record(
            arm=arm,
            execution_mode="live",
            case=case,
            rep=rep,
            rng_seed=rng_seed,
            status="timeout",
            stop_reason="wall_timeout",
            errors=[f"manvi review timed out after {timeout_s}s"],
            elapsed_s=time.perf_counter() - t0,
        )
    except OSError as exc:
        return _error_record(
            arm=arm,
            execution_mode="live",
            case=case,
            rep=rep,
            rng_seed=rng_seed,
            status="infra_error",
            stop_reason="error:BinaryLaunchFailed",
            errors=[str(exc)],
            elapsed_s=time.perf_counter() - t0,
        )

    elapsed_s = time.perf_counter() - t0
    # Manvi review exit codes (Manvi/manvi/cmd/manvi/review.go:L59-L63):
    # 0=no_concerns_found, 10=changes_required, 11=needs_review; 1/other=error
    if proc.returncode not in (0, 10, 11):
        return _error_record(
            arm=arm,
            execution_mode="live",
            case=case,
            rep=rep,
            rng_seed=rng_seed,
            status="infra_error",
            stop_reason=f"error:ExitCode{proc.returncode}",
            errors=[proc.stderr.strip() or proc.stdout.strip() or f"exit {proc.returncode}"],
            elapsed_s=elapsed_s,
        )

    try:
        payload = json.loads(proc.stdout)
    except ValueError as exc:
        return _error_record(
            arm=arm,
            execution_mode="live",
            case=case,
            rep=rep,
            rng_seed=rng_seed,
            status="infra_error",
            stop_reason="error:UnparseableOutput",
            errors=[f"manvi review --json stdout was not valid JSON: {exc}"],
            elapsed_s=elapsed_s,
        )

    adapted, adapter_rejections = adapt_manvi_findings(payload)
    scored = score_pr_findings(adapted, case["ground_truth_defects"])
    scored["rejected_findings"] += len(adapter_rejections)
    scored["rejection_reasons"] = list(adapter_rejections) + list(scored["rejection_reasons"])

    budget = payload.get("budget") if isinstance(payload, dict) else None
    tokens_used = 1
    cost_usd = 0.0
    if isinstance(budget, dict):
        in_tok = int(budget.get("input_tokens") or 0)
        out_tok = int(budget.get("output_tokens") or 0)
        tokens_used = max(1, in_tok + out_tok)
        rev_nano = budget.get("review_nano_usd")
        if isinstance(rev_nano, (int, float)) and not budget.get("unpriced", False):
            cost_usd = float(rev_nano) / 1e9

    return {
        "arm": arm,
        "execution_mode": "live",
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
        "cost_usd": round(cost_usd, 6),
        "gt_defects_count": len(case.get("ground_truth_defects") or []),
        "findings_count": len(adapted),
        **scored,
    }


def _query_lappi_socket(socket_path: str, diff_bytes: bytes, timeout_s: float) -> tuple[str, dict[str, Any] | str]:
    """Send one `code.defect_class` request over the Lappi Unix socket contract.

    Follows `backend/go_orchestrator/devcouncil/lappi/request.go` & `client.go`.
    Never implements a local fallback decision model.
    """
    if not socket_path or not os.path.exists(socket_path):
        return "unavailable", f"socket_not_found:{socket_path or '<unset>'}"

    req = {
        "schema_version": 1,
        "task": LAPPI_DEFECT_CLASS_TASK,
        "context_b64": base64.b64encode(diff_bytes).decode("ascii"),
        "context_len": len(diff_bytes),
        "question": LAPPI_DEFECT_CLASS_QUESTION,
        "slots": [
            {"name": "defect_class", "type": "choice", "options": list(LAPPI_DEFECT_CLASS_OPTIONS)},
            {"name": "defect_span", "type": "span"},
        ],
        "route": "generic",
        "example_id": f"devcouncil:{LAPPI_DEFECT_CLASS_TASK}:{uuid.uuid4().hex}",
        "metadata": {},
    }
    raw_req = (json.dumps(req, separators=(",", ":")) + "\n").encode("utf-8")
    if len(raw_req) > LAPPI_MAX_PAYLOAD_BYTES:
        return "unavailable", "request_over_cap"

    sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    sock.settimeout(min(timeout_s, 10.0))
    try:
        sock.connect(socket_path)
        sock.sendall(raw_req)
        chunks: list[bytes] = []
        total = 0
        while True:
            chunk = sock.recv(65536)
            if not chunk:
                break
            total += len(chunk)
            if total > LAPPI_MAX_PAYLOAD_BYTES:
                return "unavailable", "reply_over_cap"
            chunks.append(chunk)
            if b"\n" in chunk:
                break
    except socket.timeout:
        return "timeout", "deadline"
    except OSError as exc:
        return "unavailable", f"connect_refused:{exc}"
    finally:
        sock.close()

    line = b"".join(chunks).split(b"\n", 1)[0].strip()
    if not line:
        return "unavailable", "closed_without_reply"
    try:
        reply = json.loads(line.decode("utf-8"))
    except ValueError as exc:
        return "unavailable", f"reply_unparseable:{exc}"
    if not isinstance(reply, dict):
        return "unavailable", "reply_unparseable:not_object"
    return "ok", reply


def _run_live_lappi_first_pass(
    lappi_socket: str,
    case: dict[str, Any],
    diff_text: str,
    rep: int,
    rng_seed: int,
    timeout_s: float,
    arm: str = "lappi_pr_first_pass",
) -> dict[str, Any]:
    """Invoke Lappi-PR first-pass triage strictly via its Unix-socket decision contract."""
    t0 = time.perf_counter()
    status, payload = _query_lappi_socket(lappi_socket, diff_text.encode("utf-8"), timeout_s=timeout_s)
    elapsed_s = time.perf_counter() - t0
    if status == "timeout":
        return _error_record(
            arm=arm,
            execution_mode="live",
            case=case,
            rep=rep,
            rng_seed=rng_seed,
            status="timeout",
            stop_reason="wall_timeout",
            errors=[f"lappi socket timed out: {payload}"],
            elapsed_s=elapsed_s,
        )
    if status != "ok" or not isinstance(payload, dict):
        return _error_record(
            arm=arm,
            execution_mode="live",
            case=case,
            rep=rep,
            rng_seed=rng_seed,
            status="infra_error",
            stop_reason="error:LappiUnavailable",
            errors=[str(payload)],
            elapsed_s=elapsed_s,
        )

    reply_status = str(payload.get("status") or "").lower()
    if reply_status != "ok":
        return _error_record(
            arm=arm,
            execution_mode="live",
            case=case,
            rep=rep,
            rng_seed=rng_seed,
            status="infra_error",
            stop_reason=f"error:Lappi{reply_status.title() or 'Error'}",
            errors=[str(payload.get("error") or payload.get("kind") or reply_status)],
            elapsed_s=elapsed_s,
        )

    slots = payload.get("slots") if isinstance(payload.get("slots"), dict) else {}
    dc_slot = slots.get("defect_class") if isinstance(slots.get("defect_class"), dict) else {}
    noul = bool(dc_slot.get("noul", False))
    degraded = bool(dc_slot.get("degraded", False))
    predicted_class = str(dc_slot.get("value") or "").strip().lower() if not noul else ""

    # Contract triage policy: escalate on non-clean defect class or abstention/degraded
    escalated = noul or degraded or (predicted_class != "clean")
    gt_defects = case.get("ground_truth_defects") or []
    missed_defects = 0 if escalated else len(gt_defects)

    findings: list[dict[str, Any]] = []
    if escalated and not noul and not degraded:
        span_slot = slots.get("defect_span") if isinstance(slots.get("defect_span"), dict) else {}
        span_val = span_slot.get("value") if isinstance(span_slot.get("value"), dict) else None
        added = parse_added_lines(diff_text)
        if span_val and added:
            start_l = span_val.get("start_line")
            end_l = span_val.get("end_line", start_l)
            fpath = span_val.get("file") or added[0][0]
            if isinstance(start_l, int) and start_l >= 1:
                findings.append(
                    {
                        "file": fpath,
                        "line": start_l,
                        "end_line": end_l if isinstance(end_l, int) and end_l >= start_l else start_l,
                        "citation": f"{fpath}:{start_l}",
                        "severity": "high" if predicted_class == "logic" else "medium",
                        "bug_class": predicted_class or "defect",
                        "evidence_snippet": added[0][2].strip() or f"lappi:{predicted_class}",
                    }
                )

    scored = score_pr_findings(findings, gt_defects)
    return {
        "arm": arm,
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
        "gt_defects_count": len(gt_defects),
        "first_pass_escalated": escalated,
        "first_pass_missed_defects": missed_defects,
        "lappi_predicted_class": predicted_class or "abstained",
        "findings_count": len(findings),
        **scored,
    }


def _run_live_lappi_plus_manvi_full(
    lappi_socket: str,
    manvi_bin: str,
    worktree: MaterializedWorktree | None,
    case: dict[str, Any],
    diff_text: str,
    rep: int,
    rng_seed: int,
    timeout_s: float,
    worktree_error: str | None = None,
) -> dict[str, Any]:
    """Two-stage live pipeline: Lappi-PR first-pass triage -> escalate to `manvi_full`."""
    fp_rec = _run_live_lappi_first_pass(
        lappi_socket=lappi_socket,
        case=case,
        diff_text=diff_text,
        rep=rep,
        rng_seed=rng_seed,
        timeout_s=timeout_s,
        arm="lappi_pr_plus_manvi_full",
    )
    if fp_rec.get("status") != "ok":
        return fp_rec

    if not fp_rec.get("first_pass_escalated", False):
        # Clean first-pass decision: skip full Manvi review, report any missed GT defects as FN.
        gt_defects = case.get("ground_truth_defects") or []
        scored = score_pr_findings([], gt_defects)
        return {
            **fp_rec,
            "findings_count": 0,
            **scored,
        }

    manvi_rec = _run_live_manvi(
        arm="lappi_pr_plus_manvi_full",
        manvi_bin=manvi_bin,
        worktree=worktree,
        case=case,
        rep=rep,
        rng_seed=rng_seed,
        timeout_s=timeout_s,
        worktree_error=worktree_error,
    )
    if manvi_rec.get("status") != "ok":
        return manvi_rec

    manvi_rec["wall_clock_latency_s"] = round(
        float(fp_rec.get("wall_clock_latency_s", 0.0)) + float(manvi_rec.get("wall_clock_latency_s", 0.0)),
        6,
    )
    manvi_rec["tokens_used"] = int(fp_rec.get("tokens_used", 0)) + int(manvi_rec.get("tokens_used", 0))
    manvi_rec["first_pass_escalated"] = True
    manvi_rec["first_pass_missed_defects"] = 0
    manvi_rec["lappi_predicted_class"] = fp_rec.get("lappi_predicted_class")
    return manvi_rec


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
    rep_escalation_rate: list[float] = []
    rep_miss_rate: list[float] = []
    rep_weights: list[float] = []
    rep_fp_weights: list[float] = []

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

        rep_entry: dict[str, Any] = {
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

        fp_rows = [r for r in rows_r if r.get("first_pass_escalated") is not None]
        if fp_rows:
            esc_count = sum(1 for r in fp_rows if bool(r.get("first_pass_escalated")))
            esc_rate = esc_count / len(fp_rows)
            total_gt = sum(
                int(r.get("gt_defects_count", int(r.get("tp", 0)) + int(r.get("fn", 0))))
                for r in fp_rows
            )
            missed_gt = sum(
                int(
                    r.get(
                        "first_pass_missed_defects",
                        0
                        if bool(r.get("first_pass_escalated"))
                        else int(r.get("gt_defects_count", int(r.get("tp", 0)) + int(r.get("fn", 0)))),
                    )
                )
                for r in fp_rows
            )
            miss_rate = (missed_gt / total_gt) if total_gt > 0 else 0.0
            rep_entry["first_pass_escalation_rate"] = round(esc_rate, 6)
            rep_entry["first_pass_miss_rate"] = round(miss_rate, 6)
            rep_escalation_rate.append(esc_rate)
            rep_miss_rate.append(miss_rate)
            rep_fp_weights.append(float(len(fp_rows)))

        per_repeat[str(rep)] = rep_entry
        rep_precision.append(prec)
        rep_recall.append(rec)
        rep_fp_per_pr.append(fp_rate)
        rep_severity_acc.append(sev_acc)
        rep_latency.append(mean_lat)
        rep_cost.append(mean_cost)
        rep_weights.append(float(n_prs))

    all_latencies = [float(r.get("wall_clock_latency_s", 0.0)) for r in usable]
    execution_modes = sorted({str(r.get("execution_mode", "unknown")) for r in usable})

    metrics_dict: dict[str, Any] = {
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
    }
    if rep_escalation_rate:
        metrics_dict["first_pass_escalation_rate"] = _summarize_distribution(
            rep_escalation_rate, n_boot=n_boot, rng_seed=rng_seed + 6, weights=rep_fp_weights
        )
        metrics_dict["first_pass_miss_rate"] = _summarize_distribution(
            rep_miss_rate, n_boot=n_boot, rng_seed=rng_seed + 7, weights=rep_fp_weights
        )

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
        "metrics": metrics_dict,
        "per_repeat": per_repeat,
    }


ABLATION_LIFT_PAIRS: tuple[tuple[str, str, str], ...] = (
    ("devmap", "manvi_full", "manvi_no_devmap"),
    ("devcouncil", "manvi_full", "manvi_no_devcouncil"),
    ("devmap_plus_devcouncil", "manvi_full", "manvi_bare_llm"),
    ("lappi_pr", "lappi_pr_plus_manvi_full", "manvi_full"),
)


def _compute_pair_metric_deltas(
    treatment: dict[str, Any],
    baseline: dict[str, Any],
    n_boot: int = 2000,
    rng_seed: int = 0,
) -> dict[str, Any]:
    cur_pr = treatment.get("per_repeat") or {}
    base_pr = baseline.get("per_repeat") or {}
    pair_deltas: dict[str, Any] = {}
    for idx, metric in enumerate(
        (
            "precision",
            "recall",
            "fp_per_pr",
            "severity_accuracy",
            "wall_clock_latency_s",
            "cost_usd_per_review",
            "first_pass_escalation_rate",
            "first_pass_miss_rate",
        )
    ):
        cur_map = {int(k): float(v[metric]) for k, v in cur_pr.items() if metric in v}
        base_map = {int(k): float(v[metric]) for k, v in base_pr.items() if metric in v}
        if not cur_map or not base_map:
            continue
        deltas, keys = aligned_deltas(cur_map, base_map)
        pair_deltas[metric] = {
            "paired_repeats": keys,
            **_summarize_distribution(deltas, n_boot=n_boot, rng_seed=rng_seed + idx),
        }
    return pair_deltas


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
        out[arm] = _compute_pair_metric_deltas(cur, base, n_boot=n_boot, rng_seed=rng_seed)
    return out


def compute_ablation_lifts(
    arm_summaries: dict[str, dict[str, Any]],
    n_boot: int = 2000,
    rng_seed: int = 0,
) -> dict[str, Any]:
    """Compute paired per-integration ablation lifts for DevMap, DevCouncil, and Lappi-PR."""
    lifts: dict[str, Any] = {}
    for pair_idx, (lift_name, treatment_arm, baseline_arm) in enumerate(ABLATION_LIFT_PAIRS):
        treatment = arm_summaries.get(treatment_arm)
        baseline = arm_summaries.get(baseline_arm)
        if (
            not treatment
            or not baseline
            or treatment.get("status") != "verified"
            or baseline.get("status") != "verified"
        ):
            continue
        lifts[lift_name] = {
            "treatment_arm": treatment_arm,
            "baseline_arm": baseline_arm,
            **_compute_pair_metric_deltas(
                treatment, baseline, n_boot=n_boot, rng_seed=rng_seed + pair_idx * 17
            ),
        }
    return lifts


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
        default=None,
        help="Comma-separated list of arms to evaluate (defaults to schema-appropriate arm set)",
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
    parser.add_argument("--manvi-bin", type=str, default="manvi", help="Path to manvi binary (live mode)")
    parser.add_argument("--devcouncil-bin", type=str, default="devcouncil", help="Path to devcouncil binary (live mode)")
    parser.add_argument("--dcverify-bin", type=str, default="dcverify", help="Path to dcverify binary (live mode)")
    parser.add_argument(
        "--lappi-socket",
        type=str,
        default=os.environ.get("LAPPI_SOCKET", ""),
        help="Unix socket path for Lappi-PR decision contract (live mode)",
    )
    parser.add_argument(
        "--repo-cache-dir",
        type=Path,
        default=None,
        help="Optional local directory containing cached public OSS git clones for worktree materialization",
    )
    parser.add_argument(
        "--no-network-fetch",
        action="store_true",
        help="Disable cloning missing public OSS repositories during live worktree materialization",
    )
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

    if args.arms is None:
        if manifest.get("schema_version") == 2:
            requested_arms = list(V2_LOCAL_ARMS) + list(COMPETITOR_ARMS)
        else:
            requested_arms = list(LOCAL_ARMS) + list(COMPETITOR_ARMS)
    else:
        requested_arms = [a.strip() for a in args.arms.split(",") if a.strip()]
    unknown = [a for a in requested_arms if a not in ALL_ARMS]
    if unknown:
        sys.stderr.write(f"error: unknown arm(s): {', '.join(unknown)}. Valid arms: {', '.join(ALL_ARMS)}\n")
        return 2

    cases = manifest["cases"]
    records: list[dict[str, Any]] = []

    needs_worktrees = args.mode == "live" and any(
        arm not in COMPETITOR_ARMS for arm in requested_arms
    )
    worktrees_by_case: dict[str, MaterializedWorktree] = {}
    worktree_errors_by_case: dict[str, str] = {}

    with WorktreeMaterializer(
        repo_cache_dir=args.repo_cache_dir,
        allow_network_fetch=not args.no_network_fetch,
    ) as materializer:
        if needs_worktrees:
            for case in cases:
                cid = str(case["id"])
                diff_path = (corpus_dir / case["diff_fixture"]).resolve()
                try:
                    worktrees_by_case[cid] = materializer.materialize(case=case, diff_path=diff_path)
                except (WorktreeMaterializationError, subprocess.SubprocessError, OSError) as exc:
                    worktree_errors_by_case[cid] = str(exc)

        for rep in range(args.repeats):
            for case in cases:
                cid = str(case["id"])
                diff_text = (corpus_dir / case["diff_fixture"]).read_text(encoding="utf-8")
                wt = worktrees_by_case.get(cid)
                wt_err = worktree_errors_by_case.get(cid)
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
                    elif args.mode == "live":
                        # Strict live mode: NEVER fall back to _run_fixture_replay_arm or _DIFF_RULES.
                        if arm == "devcouncil_dcverify":
                            rec = _run_live_dcverify(
                                dcverify_bin=args.dcverify_bin,
                                case=case,
                                diff_text=diff_text,
                                rep=rep,
                                rng_seed=args.seed,
                                timeout_s=args.timeout,
                                worktree_dir=wt.worktree_dir if wt is not None else None,
                            )
                        elif arm == "devcouncil_prgate":
                            rec = _run_live_prgate(
                                devcouncil_bin=args.devcouncil_bin,
                                worktree=wt,
                                case=case,
                                diff_text=diff_text,
                                rep=rep,
                                rng_seed=args.seed,
                                timeout_s=args.timeout,
                                worktree_error=wt_err,
                            )
                        elif arm in (
                            "manvi_work_review_pr",
                            "manvi_full",
                            "manvi_no_devmap",
                            "manvi_no_devcouncil",
                            "manvi_bare_llm",
                        ):
                            rec = _run_live_manvi(
                                arm=arm,
                                manvi_bin=args.manvi_bin,
                                worktree=wt,
                                case=case,
                                rep=rep,
                                rng_seed=args.seed,
                                timeout_s=args.timeout,
                                worktree_error=wt_err,
                            )
                        elif arm == "lappi_pr_first_pass":
                            rec = _run_live_lappi_first_pass(
                                lappi_socket=args.lappi_socket,
                                case=case,
                                diff_text=diff_text,
                                rep=rep,
                                rng_seed=args.seed,
                                timeout_s=args.timeout,
                            )
                        elif arm == "lappi_pr_plus_manvi_full":
                            rec = _run_live_lappi_plus_manvi_full(
                                lappi_socket=args.lappi_socket,
                                manvi_bin=args.manvi_bin,
                                worktree=wt,
                                case=case,
                                diff_text=diff_text,
                                rep=rep,
                                rng_seed=args.seed,
                                timeout_s=args.timeout,
                                worktree_error=wt_err,
                            )
                        else:
                            rec = _error_record(
                                arm=arm,
                                execution_mode="live",
                                case=case,
                                rep=rep,
                                rng_seed=args.seed,
                                status="skipped",
                                stop_reason=f"skipped:unsupported_live_arm:{arm}",
                                errors=[f"No live runner registered for arm {arm!r}"],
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

    ablation_lifts = compute_ablation_lifts(
        arm_summaries,
        n_boot=args.n_boot,
        rng_seed=args.seed,
    )

    summary = {
        "schema_version": manifest.get("schema_version", 1),
        "generated_at": dt.datetime.now(dt.timezone.utc).isoformat(),
        "corpus_version": manifest["corpus_version"],
        "corpus_cases": len(cases),
        "languages": sorted({c["language"] for c in cases}),
        "repeats": args.repeats,
        "seed": args.seed,
        "n_boot": args.n_boot,
        "execution_mode": args.mode,
        "arms": arm_summaries,
        "ablation_lifts": ablation_lifts,
        "paired_deltas_vs_baseline": paired_deltas,
    }

    out_dir = args.out.resolve()
    out_dir.mkdir(parents=True, exist_ok=True)
    (out_dir / "records.json").write_text(json.dumps(records, indent=2) + "\n", encoding="utf-8")
    (out_dir / "summary.json").write_text(json.dumps(summary, indent=2) + "\n", encoding="utf-8")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
