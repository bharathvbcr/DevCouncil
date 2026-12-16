#!/usr/bin/env python3
"""Multi-language PR review defect benchmark and ablation harness.

Checks out pinned public OSS PR worktrees (Rust, Go, TypeScript, Swift, Python)
and executes live reviewers across:
  - Manvi (`manvi review --json`) across 4 ablation arms:
      * `manvi_work_review_pr`          (+DevMap / +DevCouncil)
      * `manvi_no_devmap`               (-DevMap / +DevCouncil, passes --no-devmap)
      * `manvi_no_devcouncil`           (+DevMap / -DevCouncil, passes --no-devcouncil)
      * `manvi_no_devmap_no_devcouncil` (-DevMap / -DevCouncil, passes both)
  - DevCouncil deterministic arms:
      * `devcouncil_prgate`             (`devcouncil pr-gate --format json`)
      * `devcouncil_dcverify`           (`dcverify check --root <worktree>`)
  - Commercial PR review arms on recorded public-fork captures:
      * `coderabbit`, `greptile`, `cursor_bugbot`, `github_copilot`, `graphite_reviewer`

Computes precision, recall, false positives per PR (FP/PR), severity accuracy,
wall-clock latency (p50, p95, IQR), and USD cost per review ($/review) across
`n >= 3` independent repeats with percentile bootstrap 95% CIs, degeneracy
warnings, ablation paired deltas (DevMap lift & DevCouncil lift), and baseline
regression deltas.

Statistical estimators (`usable_rows`, `is_infra_failure`, `sensitivity_rows`,
`weighted_mean`, `bootstrap_ci`, `ci_degeneracy`, `aligned_deltas`) follow
`Manvi/bench/mh/stats.py:L21-L59` and `L120-L289` (stdlib-only, bit-identical).

Example:
    python3 benchmarks/pr_review_bench.py --mode live --repeats 3 \
        --baseline benchmarks/results/pr-review-baseline/summary.json \
        --out /tmp/pr-review-bench
"""
from __future__ import annotations

import argparse
import datetime as dt
import json
import math
import os
import random
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any

HERE = Path(__file__).resolve().parent
DEFAULT_CORPUS = HERE / "pr_review_corpus" / "manifest.json"
DEFAULT_OUT = HERE / "results" / "pr-review-latest"
DEFAULT_CACHE_DIR = Path(tempfile.gettempdir()) / "devcouncil-pr-review-worktree-cache"

MANVI_ABLATION_ARMS: dict[str, tuple[str, ...]] = {
    "manvi_work_review_pr": (),
    "manvi_no_devmap": ("--no-devmap",),
    "manvi_no_devcouncil": ("--no-devcouncil",),
    "manvi_no_devmap_no_devcouncil": ("--no-devmap", "--no-devcouncil"),
}

LOCAL_ARMS = tuple(MANVI_ABLATION_ARMS.keys()) + (
    "devcouncil_prgate",
    "devcouncil_dcverify",
)
COMPETITOR_ARMS = (
    "coderabbit",
    "greptile",
    "cursor_bugbot",
    "github_copilot",
    "graphite_reviewer",
)
ALL_ARMS = LOCAL_ARMS + COMPETITOR_ARMS

REQUIRED_LANGUAGES = {"rust", "go", "typescript", "swift", "python"}
REQUIRED_CATEGORIES = {"injected", "historical", "clean_control"}
VALID_SEVERITIES = {"critical", "high", "medium", "low"}
SHA40_RE = re.compile(r"^[0-9a-f]{40}$")
CITATION_RE = re.compile(r"^([^:\s]+):(\d+)(?:-(\d+))?$")
HUNK_HEADER_RE = re.compile(r"^@@ -\d+(?:,\d+)? \+(\d+)(?:,(\d+))? @@")

_INJECTED_GIT_ENV = {
    "GIT_AUTHOR_NAME": "PR Benchmark Corpus",
    "GIT_AUTHOR_EMAIL": "bench@devcouncil.dev",
    "GIT_AUTHOR_DATE": "2026-12-16T00:00:00Z",
    "GIT_COMMITTER_NAME": "PR Benchmark Corpus",
    "GIT_COMMITTER_EMAIL": "bench@devcouncil.dev",
    "GIT_COMMITTER_DATE": "2026-12-16T00:00:00Z",
}

_SEVERITY_MAP = {
    "critical": "critical",
    "blocker": "critical",
    "error": "high",
    "high": "high",
    "major": "high",
    "warning": "medium",
    "warn": "medium",
    "medium": "medium",
    "minor": "low",
    "low": "low",
    "nit": "low",
    "info": "low",
}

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
    """Weighted mean Sigma w*x / Sigma w (Manvi/bench/mh/stats.py:L106-L117)."""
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
    """Paired delta = full - baseline on overlapping repeat indices (Manvi/bench/mh/stats.py:L257-L266)."""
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
# Synthetic SHA rejection & corpus validation
# ===========================================================================


def is_synthetic_sha(sha: str) -> bool:
    """Detect fabricated sequential or repetitive hex SHA-1 patterns.

    Rejects patterns such as:
      - `1a2b3c4d5e6f708192a3b4c5d6e7f8091a2b3c4d` (stride-2 constant-delta nibbles)
      - `11223344556677889900aabbccddeeff00112233` (paired repeated nibbles)
      - `0123456789abcdef...` / `fedcba9876543210...` (monotonic hex runs)
      - `000000...` / `aaaaaa...` (long identical runs or low hex diversity)
    """
    if not isinstance(sha, str) or not SHA40_RE.match(sha):
        return True
    nibbles = [int(ch, 16) for ch in sha]
    # Very low unique nibble diversity (real SHA-1 over 40 hex chars almost always has >= 10 unique digits)
    if len(set(nibbles)) <= 5:
        return True
    # 6 or more identical consecutive nibbles
    if re.search(r"([0-9a-f])\1{5,}", sha):
        return True
    # Paired-double pattern like 11223344... or aabbccdd...
    paired_matches = sum(1 for i in range(0, 40, 2) if nibbles[i] == nibbles[i + 1])
    if paired_matches >= 14:
        return True
    # Constant modular delta across adjacent or stride-2 positions (e.g., 01234567... or 1a2b3c4d...)
    for stride in (1, 2):
        deltas = [(nibbles[i + stride] - nibbles[i]) % 16 for i in range(40 - stride)]
        if deltas:
            most_common = max(deltas.count(d) for d in set(deltas))
            if most_common >= int(0.65 * len(deltas)):
                return True
    # Repeated short substring tiling (period 2..8)
    for period in range(2, 9):
        unit = sha[:period]
        if (unit * (40 // period + 1))[:40] == sha:
            return True
    return False


def validate_corpus_manifest(manifest: dict[str, Any], corpus_dir: Path | None = None) -> list[str]:
    """Validate versioned PR corpus manifest and return a list of errors (empty if valid)."""
    errors: list[str] = []
    if not isinstance(manifest, dict):
        return ["manifest root must be a JSON object"]
    if manifest.get("schema_version") != 1:
        errors.append(f"unsupported schema_version: {manifest.get('schema_version')!r}")
    if not isinstance(manifest.get("corpus_version"), str) or not manifest["corpus_version"].strip():
        errors.append("corpus_version must be a non-empty string")

    manifest_langs = manifest.get("languages")
    if isinstance(manifest_langs, list):
        if set(manifest_langs) != REQUIRED_LANGUAGES:
            errors.append(
                f"manifest languages {sorted(manifest_langs)} must equal {sorted(REQUIRED_LANGUAGES)}"
            )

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
        repo_url = case.get("repo_url")
        if not isinstance(repo_url, str) or not repo_url.strip():
            errors.append(f"{cid}: missing repo_url")
        for sha_key in ("base_sha", "head_sha"):
            sha = case.get(sha_key)
            if not isinstance(sha, str) or not SHA40_RE.match(sha):
                errors.append(f"{cid}: {sha_key} must be a 40-char lowercase hex SHA")
            elif is_synthetic_sha(sha):
                errors.append(f"{cid}: {sha_key} {sha!r} looks like a synthetic sequential SHA")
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


def _normalize_severity(raw: Any) -> str:
    return _SEVERITY_MAP.get(str(raw or "").strip().lower(), str(raw or "").strip().lower())


def _normalize_finding_location(finding: dict[str, Any]) -> tuple[str | None, int | None, int | None]:
    """Extract (file, start_line, end_line) from structured fields or `file:line` citation."""
    fpath = finding.get("file") or finding.get("path")
    start_line = finding.get("line", finding.get("start_line"))
    end_line = finding.get("end_line")

    citation = finding.get("citation") or finding.get("location")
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
        finding_sev = _normalize_severity(finding.get("severity"))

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
            if finding_sev == _normalize_severity(ground_truth_defects[match_idx]["severity"]):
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


# ===========================================================================
# Isolated git worktree checkout cache (never shares DevMap stores)
# ===========================================================================


def _make_tree_readonly(root: Path) -> None:
    """Mark checked-out files under root read-only while leaving .git metadata intact."""
    for dirpath, dirnames, filenames in os.walk(root):
        if ".git" in dirnames:
            dirnames.remove(".git")
        for fname in filenames:
            if fname == ".git":
                continue
            fpath = Path(dirpath) / fname
            if fpath.is_symlink():
                continue
            try:
                mode = fpath.stat().st_mode
                os.chmod(fpath, mode & ~(stat.S_IWUSR | stat.S_IWGRP | stat.S_IWOTH))
            except OSError:
                pass


def _make_tree_writable(root: Path) -> None:
    """Restore owner write bits so a cached worktree can be cleanly replaced or removed."""
    if not root.exists():
        return
    for dirpath, _dirnames, filenames in os.walk(root):
        dpath = Path(dirpath)
        try:
            os.chmod(dpath, dpath.stat().st_mode | stat.S_IWUSR | stat.S_IXUSR)
        except OSError:
            pass
        for fname in filenames:
            fpath = dpath / fname
            if fpath.is_symlink():
                continue
            try:
                os.chmod(fpath, fpath.stat().st_mode | stat.S_IWUSR)
            except OSError:
                pass


class WorktreeCache:
    """Clones/fetches pinned public repositories and creates isolated worktrees.

    Each corpus case gets:
      - `<cache_dir>/worktrees/<case_id>/base` (read-only checkout at `base_sha`)
      - `<cache_dir>/worktrees/<case_id>/head` (isolated checkout at `head_sha`)
      - `<cache_dir>/state/<case_id>/` (isolated XDG cache/state dirs so DevMap
        stores are never shared across worktrees)
    """

    def __init__(self, cache_dir: Path, corpus_dir: Path) -> None:
        self.cache_dir = cache_dir.resolve()
        self.corpus_dir = corpus_dir.resolve()
        self.repos_dir = self.cache_dir / "repos"
        self.worktrees_dir = self.cache_dir / "worktrees"
        self.state_dir = self.cache_dir / "state"
        self.repos_dir.mkdir(parents=True, exist_ok=True)
        self.worktrees_dir.mkdir(parents=True, exist_ok=True)
        self.state_dir.mkdir(parents=True, exist_ok=True)
        self._prepared: dict[str, dict[str, Any]] = {}

    def _repo_slug(self, repository: str) -> str:
        return re.sub(r"[^A-Za-z0-9._-]+", "__", repository.strip())

    def _run_git(self, args: list[str], cwd: Path | None = None, env: dict[str, str] | None = None) -> str:
        proc = subprocess.run(
            ["git", *args],
            cwd=str(cwd) if cwd else None,
            env=env,
            capture_output=True,
            text=True,
        )
        if proc.returncode != 0:
            raise RuntimeError(
                f"git {' '.join(args)} failed (exit {proc.returncode}): {proc.stderr.strip() or proc.stdout.strip()}"
            )
        return proc.stdout.strip()

    def _has_commit(self, bare_repo: Path, sha: str) -> bool:
        proc = subprocess.run(
            ["git", "-C", str(bare_repo), "cat-file", "-e", f"{sha}^{{commit}}"],
            capture_output=True,
            text=True,
        )
        return proc.returncode == 0

    def ensure_bare_repo(self, repository: str, repo_url: str, needed_shas: list[str]) -> Path:
        bare_path = self.repos_dir / f"{self._repo_slug(repository)}.git"
        if not bare_path.exists():
            self._run_git(["init", "--bare", "-q", str(bare_path)])
            self._run_git(["-C", str(bare_path), "remote", "add", "origin", repo_url])
        else:
            # Ensure origin points to repo_url
            proc = subprocess.run(
                ["git", "-C", str(bare_path), "remote", "set-url", "origin", repo_url],
                capture_output=True,
                text=True,
            )
            if proc.returncode != 0:
                self._run_git(["-C", str(bare_path), "remote", "add", "origin", repo_url])

        missing = [sha for sha in needed_shas if not self._has_commit(bare_path, sha)]
        if not missing:
            return bare_path

        # Try fetching individual pinned SHAs first (fast on GitHub and local repos).
        for sha in list(missing):
            proc = subprocess.run(
                ["git", "-C", str(bare_path), "fetch", "--no-tags", "--depth=2", "origin", sha],
                capture_output=True,
                text=True,
            )
            if proc.returncode == 0 and self._has_commit(bare_path, sha):
                missing.remove(sha)

        # Fallback: shallow fetch of default branch history if any commit still missing.
        if missing:
            self._run_git(["-C", str(bare_path), "fetch", "--no-tags", "--depth=120", "origin"])
            still_missing = [sha for sha in missing if not self._has_commit(bare_path, sha)]
            if still_missing:
                self._run_git(["-C", str(bare_path), "fetch", "--no-tags", "--unshallow", "origin"])

        for sha in needed_shas:
            if not self._has_commit(bare_path, sha):
                raise RuntimeError(f"commit {sha} not found in {repo_url} after fetch")
        return bare_path

    def prepare_case(self, case: dict[str, Any]) -> dict[str, Any]:
        """Return isolated base/head worktree paths and per-case state dirs."""
        cid = case["id"]
        if cid in self._prepared:
            return self._prepared[cid]

        base_sha = case["base_sha"]
        head_sha = case["head_sha"]
        category = case["category"]
        needed = [base_sha] if category == "injected" else [base_sha, head_sha]
        bare_repo = self.ensure_bare_repo(case["repository"], case["repo_url"], needed)

        case_wt_root = self.worktrees_dir / cid
        base_wt = case_wt_root / "base"
        head_wt = case_wt_root / "head"
        case_state = self.state_dir / cid
        case_cache = case_state / "xdg-cache"
        case_xdg_state = case_state / "xdg-state"
        case_wt_root.mkdir(parents=True, exist_ok=True)
        case_cache.mkdir(parents=True, exist_ok=True)
        case_xdg_state.mkdir(parents=True, exist_ok=True)

        # Prepare read-only base worktree
        if not self._is_valid_worktree_at(base_wt, base_sha):
            self._remove_worktree(bare_repo, base_wt)
            self._run_git(
                ["-C", str(bare_repo), "worktree", "add", "--force", "--detach", str(base_wt), base_sha]
            )
            _make_tree_readonly(base_wt)

        # Prepare isolated head worktree
        if not self._is_valid_worktree_at(head_wt, head_sha):
            self._remove_worktree(bare_repo, head_wt)
            if category == "injected" and not self._has_commit(bare_repo, head_sha):
                self._run_git(
                    ["-C", str(bare_repo), "worktree", "add", "--force", "--detach", str(head_wt), base_sha]
                )
                fixture_path = (self.corpus_dir / case["diff_fixture"]).resolve()
                self._run_git(["-C", str(head_wt), "apply", str(fixture_path)])
                self._run_git(["-C", str(head_wt), "add", "-A"])
                commit_env = {**os.environ, **_INJECTED_GIT_ENV}
                self._run_git(
                    ["-C", str(head_wt), "commit", "-q", "-m", f"bench(injected): {cid}"],
                    env=commit_env,
                )
                actual_head = self._run_git(["-C", str(head_wt), "rev-parse", "HEAD"])
                head_sha = actual_head
            else:
                self._run_git(
                    ["-C", str(bare_repo), "worktree", "add", "--force", "--detach", str(head_wt), head_sha]
                )
            _make_tree_readonly(head_wt)

        info = {
            "case_id": cid,
            "bare_repo": bare_repo,
            "base_worktree": base_wt,
            "head_worktree": head_wt,
            "base_sha": base_sha,
            "head_sha": head_sha,
            "xdg_cache_home": case_cache,
            "xdg_state_home": case_xdg_state,
        }
        self._prepared[cid] = info
        return info

    def _is_valid_worktree_at(self, wt: Path, expected_sha: str) -> bool:
        if not wt.is_dir():
            return False
        proc = subprocess.run(
            ["git", "-C", str(wt), "rev-parse", "--verify", "HEAD^{commit}"],
            capture_output=True,
            text=True,
        )
        if proc.returncode != 0 or proc.stdout.strip() != expected_sha:
            return False
        status = subprocess.run(
            ["git", "-C", str(wt), "status", "--porcelain=v1", "--untracked-files=no"],
            capture_output=True,
            text=True,
        )
        return status.returncode == 0 and status.stdout.strip() == ""

    def _remove_worktree(self, bare_repo: Path, wt: Path) -> None:
        if wt.exists():
            _make_tree_writable(wt)
            subprocess.run(
                ["git", "-C", str(bare_repo), "worktree", "remove", "--force", str(wt)],
                capture_output=True,
                text=True,
            )
            if wt.exists():
                shutil.rmtree(wt, ignore_errors=True)
            subprocess.run(
                ["git", "-C", str(bare_repo), "worktree", "prune"],
                capture_output=True,
                text=True,
            )


# ===========================================================================
# Live reviewer subprocess runners
# ===========================================================================


def _isolated_env(wt_info: dict[str, Any], extra: dict[str, str] | None = None) -> dict[str, str]:
    env = dict(os.environ)
    env["XDG_CACHE_HOME"] = str(wt_info["xdg_cache_home"])
    env["XDG_STATE_HOME"] = str(wt_info["xdg_state_home"])
    if extra:
        for k, v in extra.items():
            if v:
                env[k] = v
    return env


def _error_record(
    arm: str,
    case: dict[str, Any],
    rep: int,
    rng_seed: int,
    status: str,
    stop_reason: str,
    errors: list[str],
    elapsed_s: float,
    execution_mode: str = "live",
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
        "tp": 0,
        "fp": 0,
        "fn": 0,
        "severity_matches": 0,
        "rejected_findings": 0,
    }


def _extract_manvi_findings(payload: dict[str, Any], include_prgate: bool) -> list[dict[str, Any]]:
    """Normalize serve.PRReviewResult JSON into benchmark findings with file:line + evidence."""
    findings: list[dict[str, Any]] = []
    seen: set[tuple[str, int, str]] = set()

    review_record = payload.get("review_record") or {}
    for item in review_record.get("findings") or []:
        if not isinstance(item, dict):
            continue
        loc = str(item.get("location") or "").strip()
        fpath, start_line, end_line = _normalize_finding_location(
            {"citation": loc, "file": item.get("path") or item.get("file"), "line": item.get("line")}
        )
        evidence = str(item.get("quote") or item.get("evidence_snippet") or item.get("summary") or "").strip()
        sev = _normalize_severity(item.get("severity"))
        key = (fpath or "", start_line or 0, evidence[:80])
        if key in seen:
            continue
        seen.add(key)
        findings.append(
            {
                "file": fpath,
                "line": start_line,
                "end_line": end_line,
                "citation": loc or (f"{fpath}:{start_line}" if fpath and start_line else ""),
                "severity": sev,
                "evidence_snippet": evidence,
            }
        )

    if include_prgate:
        pr_gate = payload.get("pr_gate") or {}
        for item in pr_gate.get("findings") or []:
            if not isinstance(item, dict):
                continue
            fpath = item.get("path")
            line = item.get("line")
            evidence = str(item.get("evidence_redacted") or item.get("message") or "").strip()
            sev = _normalize_severity(item.get("severity"))
            key = (str(fpath or ""), int(line or 0), evidence[:80])
            if key in seen:
                continue
            seen.add(key)
            findings.append(
                {
                    "file": fpath,
                    "line": line,
                    "end_line": line,
                    "citation": f"{fpath}:{line}" if fpath and line else "",
                    "severity": sev,
                    "evidence_snippet": evidence,
                }
            )
    return findings


def _run_live_manvi(
    arm: str,
    ablation_flags: tuple[str, ...],
    manvi_bin: str,
    devmap_bin: str | None,
    dcverify_bin: str | None,
    case: dict[str, Any],
    wt_info: dict[str, Any],
    rep: int,
    rng_seed: int,
    timeout_s: float,
) -> dict[str, Any]:
    """Invoke live `manvi review --checkout <dir> --base <base> --head <head> --json`."""
    cmd = [
        manvi_bin,
        "review",
        "--checkout",
        str(wt_info["head_worktree"]),
        "--base",
        wt_info["base_sha"],
        "--head",
        wt_info["head_sha"],
        "--repo",
        case["repository"],
        "--title",
        case["title"],
        "--json",
        *ablation_flags,
    ]
    extra_env: dict[str, str] = {}
    if devmap_bin:
        extra_env["MANVI_MAP_BINARY"] = devmap_bin
    if dcverify_bin:
        extra_env["MANVI_VERIFY_BINARY"] = dcverify_bin
    env = _isolated_env(wt_info, extra_env)

    t0 = time.perf_counter()
    try:
        proc = subprocess.run(
            cmd,
            env=env,
            capture_output=True,
            text=True,
            timeout=timeout_s,
        )
    except subprocess.TimeoutExpired:
        return _error_record(
            arm,
            case,
            rep,
            rng_seed,
            "timeout",
            "wall_timeout",
            [f"manvi review timed out after {timeout_s}s"],
            time.perf_counter() - t0,
        )
    except OSError as exc:
        return _error_record(
            arm,
            case,
            rep,
            rng_seed,
            "infra_error",
            "error:BinaryLaunchFailed",
            [str(exc)],
            time.perf_counter() - t0,
        )

    elapsed_s = time.perf_counter() - t0
    # Exit codes: 0 = no_concerns_found, 10 = changes_required, 11 = needs_review; 1 = error.
    if proc.returncode not in (0, 10, 11):
        err_msg = (proc.stderr or proc.stdout or f"exit {proc.returncode}").strip()
        return _error_record(
            arm,
            case,
            rep,
            rng_seed,
            "infra_error",
            f"error:ExitCode{proc.returncode}",
            [err_msg[:500]],
            elapsed_s,
        )

    try:
        payload = json.loads(proc.stdout)
    except ValueError as exc:
        return _error_record(
            arm,
            case,
            rep,
            rng_seed,
            "infra_error",
            "error:InvalidJSON",
            [f"manvi review emitted invalid JSON: {exc}"],
            elapsed_s,
        )

    include_prgate = "--no-devcouncil" not in ablation_flags
    findings = _extract_manvi_findings(payload, include_prgate=include_prgate)
    budget = payload.get("budget") or {}
    tokens_used = int(budget.get("input_tokens", 0) or 0) + int(budget.get("output_tokens", 0) or 0)
    review_nano = budget.get("review_nano_usd")
    cost_usd = float(review_nano) / 1e9 if isinstance(review_nano, (int, float)) else 0.0

    scored = score_pr_findings(findings, case["ground_truth_defects"])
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
        "tokens_used": max(1, tokens_used),
        "wall_clock_latency_s": round(elapsed_s, 6),
        "cost_usd": round(cost_usd, 8),
        "findings_count": len(findings),
        "ablation_flags": list(ablation_flags),
        **scored,
    }


def _run_live_prgate(
    devcouncil_bin: str,
    devmap_bin: str | None,
    dcverify_bin: str | None,
    case: dict[str, Any],
    wt_info: dict[str, Any],
    rep: int,
    rng_seed: int,
    timeout_s: float,
) -> dict[str, Any]:
    """Invoke live `devcouncil pr-gate --base SHA --head SHA --repo DIR --format json`."""
    cmd = [
        devcouncil_bin,
        "pr-gate",
        "--base",
        wt_info["base_sha"],
        "--head",
        wt_info["head_sha"],
        "--repo",
        str(wt_info["head_worktree"]),
        "--format",
        "json",
        "--check-collisions=false",
    ]
    if devmap_bin:
        cmd.extend(["--devmap", devmap_bin])
    if dcverify_bin:
        cmd.extend(["--dcverify", dcverify_bin])
    env = _isolated_env(wt_info)

    t0 = time.perf_counter()
    try:
        proc = subprocess.run(
            cmd,
            env=env,
            capture_output=True,
            text=True,
            timeout=timeout_s,
        )
    except subprocess.TimeoutExpired:
        return _error_record(
            "devcouncil_prgate",
            case,
            rep,
            rng_seed,
            "timeout",
            "wall_timeout",
            [f"devcouncil pr-gate timed out after {timeout_s}s"],
            time.perf_counter() - t0,
        )
    except OSError as exc:
        return _error_record(
            "devcouncil_prgate",
            case,
            rep,
            rng_seed,
            "infra_error",
            "error:BinaryLaunchFailed",
            [str(exc)],
            time.perf_counter() - t0,
        )

    elapsed_s = time.perf_counter() - t0
    if proc.returncode not in (0, 1):
        err_msg = (proc.stderr or proc.stdout or f"exit {proc.returncode}").strip()
        return _error_record(
            "devcouncil_prgate",
            case,
            rep,
            rng_seed,
            "infra_error",
            f"error:ExitCode{proc.returncode}",
            [err_msg[:500]],
            elapsed_s,
        )

    try:
        payload = json.loads(proc.stdout)
    except ValueError as exc:
        return _error_record(
            "devcouncil_prgate",
            case,
            rep,
            rng_seed,
            "infra_error",
            "error:InvalidJSON",
            [f"devcouncil pr-gate emitted invalid JSON: {exc}"],
            elapsed_s,
        )

    findings: list[dict[str, Any]] = []
    for item in payload.get("findings") or []:
        if not isinstance(item, dict):
            continue
        fpath = item.get("path")
        line = item.get("line")
        evidence = str(item.get("evidence_redacted") or item.get("message") or "").strip()
        findings.append(
            {
                "file": fpath,
                "line": line,
                "end_line": line,
                "citation": f"{fpath}:{line}" if fpath and line else "",
                "severity": _normalize_severity(item.get("severity")),
                "evidence_snippet": evidence,
            }
        )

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
        "tokens_used": 1,
        "wall_clock_latency_s": round(elapsed_s, 6),
        "cost_usd": 0.0,
        "findings_count": len(findings),
        **scored,
    }


def _run_live_dcverify(
    dcverify_bin: str,
    case: dict[str, Any],
    wt_info: dict[str, Any],
    rep: int,
    rng_seed: int,
    timeout_s: float,
) -> dict[str, Any]:
    """Invoke live `dcverify check --root <worktree>` on the real git diff of the worktree."""
    t0 = time.perf_counter()
    try:
        diff_proc = subprocess.run(
            [
                "git",
                "-C",
                str(wt_info["head_worktree"]),
                "diff",
                "--no-ext-diff",
                f"{wt_info['base_sha']}..{wt_info['head_sha']}",
            ],
            capture_output=True,
            text=True,
            timeout=timeout_s,
        )
        if diff_proc.returncode != 0:
            return _error_record(
                "devcouncil_dcverify",
                case,
                rep,
                rng_seed,
                "infra_error",
                f"error:GitDiffExit{diff_proc.returncode}",
                [diff_proc.stderr.strip() or "git diff failed"],
                time.perf_counter() - t0,
            )
        diff_text = diff_proc.stdout
        proc = subprocess.run(
            [dcverify_bin, "check", "--root", str(wt_info["head_worktree"])],
            input=diff_text,
            env=_isolated_env(wt_info),
            capture_output=True,
            text=True,
            timeout=timeout_s,
        )
    except subprocess.TimeoutExpired:
        return _error_record(
            "devcouncil_dcverify",
            case,
            rep,
            rng_seed,
            "timeout",
            "wall_timeout",
            [f"dcverify timed out after {timeout_s}s"],
            time.perf_counter() - t0,
        )
    except OSError as exc:
        return _error_record(
            "devcouncil_dcverify",
            case,
            rep,
            rng_seed,
            "infra_error",
            "error:BinaryLaunchFailed",
            [str(exc)],
            time.perf_counter() - t0,
        )

    elapsed_s = time.perf_counter() - t0
    if proc.returncode not in (0, 1):
        return _error_record(
            "devcouncil_dcverify",
            case,
            rep,
            rng_seed,
            "infra_error",
            f"error:ExitCode{proc.returncode}",
            [(proc.stderr or proc.stdout or f"exit {proc.returncode}").strip()[:500]],
            elapsed_s,
        )

    try:
        payload = json.loads(proc.stdout)
    except ValueError as exc:
        return _error_record(
            "devcouncil_dcverify",
            case,
            rep,
            rng_seed,
            "infra_error",
            "error:InvalidJSON",
            [f"dcverify emitted invalid JSON: {exc}"],
            elapsed_s,
        )

    if payload.get("ok") is False:
        return _error_record(
            "devcouncil_dcverify",
            case,
            rep,
            rng_seed,
            "infra_error",
            "error:DCVerifyError",
            [str(payload.get("error") or "dcverify returned ok=false")],
            elapsed_s,
        )

    findings: list[dict[str, Any]] = []
    for item in payload.get("findings") or []:
        if not isinstance(item, dict):
            continue
        fpath = item.get("path") or item.get("file")
        line = item.get("line")
        evidence = str(
            item.get("evidence_snippet") or item.get("evidence") or item.get("message") or ""
        ).strip()
        findings.append(
            {
                "file": fpath,
                "line": line,
                "end_line": line,
                "citation": f"{fpath}:{line}" if fpath and line else "",
                "severity": _normalize_severity(item.get("severity")),
                "evidence_snippet": evidence,
            }
        )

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
        return _error_record(
            arm,
            case,
            rep,
            rng_seed,
            "skipped",
            "skipped:proprietary_redaction_required",
            ["Non-public repo requires dc-redact redaction and explicit consent"],
            0.0,
            execution_mode="competitor_fork_replay",
        )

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

    return _error_record(
        arm,
        case,
        rep,
        rng_seed,
        "unverified",
        "skipped:missing_credentials_or_fork_replay",
        [f"Competitor arm {arm!r} not run: missing credentials or recorded fork replay"],
        0.0,
        execution_mode="competitor_fork_replay",
    )


# ===========================================================================
# Aggregation, ablation paired deltas & summary computation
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


def _paired_arm_deltas(
    full_summary: dict[str, Any],
    base_summary: dict[str, Any],
    n_boot: int = 2000,
    rng_seed: int = 0,
) -> dict[str, Any]:
    cur_pr = full_summary.get("per_repeat") or {}
    base_pr = base_summary.get("per_repeat") or {}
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
    return arm_deltas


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
        out[arm] = _paired_arm_deltas(cur, base, n_boot=n_boot, rng_seed=rng_seed)
    return out


ABLATION_CONTRASTS: tuple[tuple[str, str, str, str], ...] = (
    ("devmap_lift", "manvi_work_review_pr", "manvi_no_devmap", "+DevMap/+DevCouncil vs -DevMap/+DevCouncil"),
    ("devcouncil_lift", "manvi_work_review_pr", "manvi_no_devcouncil", "+DevMap/+DevCouncil vs +DevMap/-DevCouncil"),
    (
        "combined_lift",
        "manvi_work_review_pr",
        "manvi_no_devmap_no_devcouncil",
        "+DevMap/+DevCouncil vs -DevMap/-DevCouncil",
    ),
    (
        "devmap_only_lift",
        "manvi_no_devcouncil",
        "manvi_no_devmap_no_devcouncil",
        "+DevMap/-DevCouncil vs -DevMap/-DevCouncil",
    ),
    (
        "devcouncil_only_lift",
        "manvi_no_devmap",
        "manvi_no_devmap_no_devcouncil",
        "-DevMap/+DevCouncil vs -DevMap/-DevCouncil",
    ),
)


def compute_ablation_deltas(
    arm_summaries: dict[str, dict[str, Any]],
    n_boot: int = 2000,
    rng_seed: int = 0,
) -> dict[str, Any]:
    """Compute paired DevMap and DevCouncil lift across the four Manvi ablation arms."""
    out: dict[str, Any] = {}
    for idx, (label, full_arm, base_arm, description) in enumerate(ABLATION_CONTRASTS):
        full = arm_summaries.get(full_arm)
        base = arm_summaries.get(base_arm)
        if not full or not base:
            continue
        if full.get("status") != "verified" or base.get("status") != "verified":
            out[label] = {
                "full_arm": full_arm,
                "baseline_arm": base_arm,
                "description": description,
                "status": "unverified",
                "metrics": None,
            }
            continue
        out[label] = {
            "full_arm": full_arm,
            "baseline_arm": base_arm,
            "description": description,
            "status": "verified",
            "metrics": _paired_arm_deltas(full, base, n_boot=n_boot, rng_seed=rng_seed + idx * 10),
        }
    return out


# ===========================================================================
# CLI entry point
# ===========================================================================


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Multi-language PR review defect benchmark and ablation harness (n >= 3 repeats)."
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
    parser.add_argument("--seed", type=int, default=20261216, help="Deterministic RNG seed")
    parser.add_argument("--n-boot", type=int, default=2000, help="Bootstrap resamples for 95%% CI")
    parser.add_argument(
        "--mode",
        choices=("live",),
        default="live",
        help="Execution mode for local arms (live worktree execution only)",
    )
    parser.add_argument(
        "--cache-dir",
        type=Path,
        default=DEFAULT_CACHE_DIR,
        help="Directory for bare repo mirrors, isolated worktrees, and per-worktree state",
    )
    parser.add_argument("--manvi-bin", type=str, default="manvi", help="Path to manvi binary")
    parser.add_argument("--devcouncil-bin", type=str, default="devcouncil", help="Path to devcouncil binary")
    parser.add_argument("--dcverify-bin", type=str, default="dcverify", help="Path to dcverify binary")
    parser.add_argument("--devmap-bin", type=str, default=None, help="Optional path to devmap binary")
    parser.add_argument("--timeout", type=float, default=120.0, help="Per-invocation timeout in seconds")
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
    needs_worktrees = any(a in LOCAL_ARMS for a in requested_arms)
    wt_cache = WorktreeCache(args.cache_dir, corpus_dir) if needs_worktrees else None

    prepared_cases: dict[str, dict[str, Any]] = {}
    checkout_errors: dict[str, str] = {}
    if wt_cache is not None:
        for case in cases:
            try:
                prepared_cases[case["id"]] = wt_cache.prepare_case(case)
            except Exception as exc:
                checkout_errors[case["id"]] = str(exc)

    records: list[dict[str, Any]] = []
    for rep in range(args.repeats):
        for case in cases:
            cid = case["id"]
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
                elif cid in checkout_errors:
                    rec = _error_record(
                        arm,
                        case,
                        rep,
                        args.seed,
                        "infra_error",
                        "error:WorktreeCheckoutFailed",
                        [checkout_errors[cid]],
                        0.0,
                    )
                elif arm in MANVI_ABLATION_ARMS:
                    rec = _run_live_manvi(
                        arm=arm,
                        ablation_flags=MANVI_ABLATION_ARMS[arm],
                        manvi_bin=args.manvi_bin,
                        devmap_bin=args.devmap_bin,
                        dcverify_bin=args.dcverify_bin,
                        case=case,
                        wt_info=prepared_cases[cid],
                        rep=rep,
                        rng_seed=args.seed,
                        timeout_s=args.timeout,
                    )
                elif arm == "devcouncil_prgate":
                    rec = _run_live_prgate(
                        devcouncil_bin=args.devcouncil_bin,
                        devmap_bin=args.devmap_bin,
                        dcverify_bin=args.dcverify_bin,
                        case=case,
                        wt_info=prepared_cases[cid],
                        rep=rep,
                        rng_seed=args.seed,
                        timeout_s=args.timeout,
                    )
                elif arm == "devcouncil_dcverify":
                    rec = _run_live_dcverify(
                        dcverify_bin=args.dcverify_bin,
                        case=case,
                        wt_info=prepared_cases[cid],
                        rep=rep,
                        rng_seed=args.seed,
                        timeout_s=args.timeout,
                    )
                else:
                    rec = _error_record(
                        arm,
                        case,
                        rep,
                        args.seed,
                        "infra_error",
                        "error:UnsupportedArm",
                        [f"Unsupported arm: {arm}"],
                        0.0,
                    )
                records.append(rec)

    arm_summaries = {
        arm: summarize_arm(arm, records, repeats=args.repeats, rng_seed=args.seed, n_boot=args.n_boot)
        for arm in requested_arms
    }

    ablation_deltas = compute_ablation_deltas(
        arm_summaries,
        n_boot=args.n_boot,
        rng_seed=args.seed,
    )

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
        "ablation_deltas": ablation_deltas,
        "paired_deltas_vs_baseline": paired_deltas,
    }

    out_dir = args.out.resolve()
    out_dir.mkdir(parents=True, exist_ok=True)
    (out_dir / "records.json").write_text(json.dumps(records, indent=2) + "\n", encoding="utf-8")
    (out_dir / "summary.json").write_text(json.dumps(summary, indent=2) + "\n", encoding="utf-8")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
