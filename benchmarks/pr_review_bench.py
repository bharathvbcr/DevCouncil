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
import datetime as dt
import hashlib
import ipaddress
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
import urllib.parse
import uuid
from pathlib import Path
from typing import Any

HERE = Path(__file__).resolve().parent
DEFAULT_CORPUS = HERE / "pr_review_corpus" / "manifest.json"
DEFAULT_CORPUS_V2 = HERE / "pr_review_corpus" / "v2" / "manifest.json"
DEFAULT_CORPUS_V3 = HERE / "pr_review_corpus" / "v3" / "manifest.json"
DEFAULT_OUT = HERE / "results" / "pr-review-latest"

V1_LOCAL_ARMS = ("manvi_work_review_pr", "devcouncil_prgate", "devcouncil_dcverify")
ABLATION_ARMS = (
    "manvi_full",
    "manvi_no_devmap",
    "manvi_no_devcouncil",
    "manvi_bare_llm",
    "lappi_pr_first_pass",
    "lappi_pr_plus_manvi_full",
)
LOCAL_ARMS = V1_LOCAL_ARMS + ABLATION_ARMS
COMPETITOR_ARMS = (
    "coderabbit",
    "greptile",
    "cursor_bugbot",
    "github_copilot",
    "graphite_reviewer",
)
ALL_ARMS = LOCAL_ARMS + COMPETITOR_ARMS

REQUIRED_LANGUAGES = {"go", "rust", "typescript", "python", "java"}
REQUIRED_LANGUAGES_V2 = {"rust", "go", "typescript", "swift", "python"}
REQUIRED_CATEGORIES = {"injected", "historical", "clean_control"}
VALID_SEVERITIES = {"critical", "high", "medium", "low"}
SHA40_RE = re.compile(r"^[0-9a-f]{40}$")
SHA256_RE = re.compile(r"^[0-9a-f]{64}$")
CITATION_RE = re.compile(r"^([^:\s]+):(\d+)(?:-(\d+))?$")
HUNK_HEADER_RE = re.compile(r"^@@ -\d+(?:,\d+)? \+(\d+)(?:,(\d+))? @@")

_LAPPI_DEFECT_CLASS_TASK = "code.defect_class"
_LAPPI_DEFECT_CLASS_QUESTION = "What kind of change is this diff, and which lines does it touch?"
_LAPPI_DEFECT_CLASS_OPTIONS = ["stub", "logic", "cosmetic", "clean"]
_LAPPI_MAX_PAYLOAD_BYTES = 1_572_864
_LAPPI_MAX_FILES_PER_RUN = 16
_MEDIUM_MAJOR_CATEGORIES = {"style", "maintainability", "readability", "docs", "cleanup"}

MIN_V3_REPO_FILES = 10
FORBIDDEN_PACKAGER_AUTHORS = frozenset({"devcouncil corpus packager"})
FORBIDDEN_PACKAGER_EMAILS = frozenset({"corpus-packager@devcouncil.local"})
_LEAK_TOKEN_RE = re.compile(r"\bBUG\b")
_LEAK_COMMENT_PHRASE_RE = re.compile(
    r"\b("
    r"injected\s+defect|intentional\s+bug|planted\s+(?:bug|defect)|"
    r"seeded\s+(?:bug|defect)|synthetic\s+defect|ground[\s_-]*truth\s+defect"
    r")\b",
    re.IGNORECASE,
)
_COMMENT_EXTRACT_RE = re.compile(
    r"(?:^\s*(?://|#|/\*|\*|--)\s*(?P<full>.+)$)|(?:\s+(?://|#)\s*(?P<inline>.+)$)"
)
_WORD_RE = re.compile(r"[a-zA-Z_][a-zA-Z0-9_]{3,}")
_STOPWORDS = frozenset(
    {
        "about",
        "after",
        "before",
        "from",
        "have",
        "into",
        "more",
        "over",
        "return",
        "returns",
        "that",
        "their",
        "them",
        "then",
        "there",
        "these",
        "this",
        "used",
        "uses",
        "using",
        "when",
        "where",
        "which",
        "while",
        "will",
        "with",
        "without",
    }
)

# ===========================================================================
# Statistical estimators & failure classification
# Reused from Manvi/bench/mh/stats.py:L21-L59 and L120-L289 (stdlib only).
# ===========================================================================

_TIMEOUT_TOKENS = ("timed out", "timeouterror", "wall_timeout")
_SHALLOW_BUNDLE_DEGRADED_CODES = frozenset(
    {
        "diagnostics_dead_incomplete",
        "diagnostics_graph_intel_incomplete",
        "diagnostics_clones_incomplete",
        "blast_impact_incomplete",
        "blast_affected_tests_incomplete",
        "blast_file_not_indexed",
    }
)


def is_degraded_run(row: Any) -> bool:
    """True when an invocation completed in a degraded state (e.g. ok_degraded or degraded=True)."""
    if not isinstance(row, dict):
        return False
    if bool(row.get("degraded")):
        return True
    status = str(row.get("status") or "").lower()
    stop = str(row.get("stop_reason") or "").lower()
    return status == "degraded" or stop == "ok_degraded" or stop.startswith("degraded:")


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
    """Drop starved/timed-out/skipped/degraded rows and infra failures so invalid runs never enter verified denominators."""
    return [
        r
        for r in (rows or [])
        if isinstance(r, dict)
        and not is_starved_episode(r)
        and not is_infra_failure(r)
        and not is_timeout_failure(r)
        and not is_skipped_run(r)
        and not is_degraded_run(r)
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
# Corpus validation, bundle SHA-256 verification & offline worktree extraction
# ===========================================================================


def verify_bundle_sha256(bundle_path: Path, expected_sha256: str) -> tuple[bool, str]:
    """Verify a local git bundle exists and matches its pinned 64-hex SHA-256 digest."""
    if not bundle_path.is_file():
        return False, "missing_bundle"
    if not isinstance(expected_sha256, str) or not SHA256_RE.match(expected_sha256):
        return False, "invalid_expected_sha256"
    h = hashlib.sha256()
    try:
        with bundle_path.open("rb") as fh:
            for chunk in iter(lambda: fh.read(65536), b""):
                h.update(chunk)
    except OSError:
        return False, "bundle_read_error"
    if h.hexdigest() != expected_sha256:
        return False, "checksum_mismatch"
    return True, "ok"


def _isolated_subprocess_env(
    extra_env: dict[str, str] | None = None,
    sandbox_home: Path | None = None,
) -> dict[str, str]:
    """Construct a network-isolated, credential-scrubbed environment for offline live runs."""
    scrub_prefixes = ("AWS_", "ANTHROPIC_", "OPENAI_", "GITHUB_", "GH_", "GOOGLE_", "AZURE_")
    scrub_exact = {
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
        "MANVI_PR_REVIEW_ALLOW_EGRESS",
    }
    env: dict[str, str] = {}
    for key, val in os.environ.items():
        if key in scrub_exact or any(key.startswith(pref) for pref in scrub_prefixes):
            continue
        env[key] = val
    env["GIT_TERMINAL_PROMPT"] = "0"
    env["GIT_CONFIG_NOSYSTEM"] = "1"
    env["GIT_ALLOW_PROTOCOL"] = "file"
    env["NO_PROXY"] = "127.0.0.1,localhost,::1"
    env["no_proxy"] = "127.0.0.1,localhost,::1"
    env["MANVI_PR_REVIEW_ALLOW_EGRESS"] = ""
    if sandbox_home is not None:
        sandbox_home.mkdir(parents=True, exist_ok=True)
        env["HOME"] = str(sandbox_home)
        env["XDG_STATE_HOME"] = str(sandbox_home / ".state")
        env["XDG_CACHE_HOME"] = str(sandbox_home / ".cache")
    if extra_env:
        env.update(extra_env)
    return env


def unpack_bundle_worktree(
    bundle_path: Path,
    base_sha: str,
    head_sha: str,
    tmp_root: Path,
) -> tuple[Path, str]:
    """Unpack a verified local git bundle into an ephemeral offline worktree at head_sha.

    Returns (worktree_dir, unified_diff_text). Makes zero network calls (GIT_ALLOW_PROTOCOL=file).
    """
    env = _isolated_subprocess_env()
    bare_dir = tmp_root / "bare.git"
    worktree_dir = tmp_root / "worktree"

    def _git(args: list[str]) -> str:
        proc = subprocess.run(["git", *args], capture_output=True, text=True, env=env)
        if proc.returncode != 0:
            raise RuntimeError(f"git {' '.join(args)} failed: {proc.stderr.strip()}")
        return proc.stdout

    _git(["init", "--bare", "-q", str(bare_dir)])
    _git(["-C", str(bare_dir), "fetch", "-q", str(bundle_path.resolve()), "refs/*:refs/*"])
    _git(["-C", str(bare_dir), "cat-file", "-e", f"{base_sha}^{{commit}}"])
    _git(["-C", str(bare_dir), "cat-file", "-e", f"{head_sha}^{{commit}}"])
    _git(["-C", str(bare_dir), "worktree", "add", "-q", "--detach", str(worktree_dir), head_sha])
    diff_text = _git(["-C", str(worktree_dir), "diff", f"{base_sha}..{head_sha}"])
    return worktree_dir, diff_text


def _extract_comment_text(line_text: str) -> str | None:
    """Extract comment body from an added source line, or None if no comment is present."""
    m = _COMMENT_EXTRACT_RE.search(line_text)
    if not m:
        return None
    body = m.group("full") if m.group("full") is not None else m.group("inline")
    if body is None:
        return None
    cleaned = body.strip().rstrip("*/").strip()
    return cleaned or None


def _significant_tokens(text: str) -> set[str]:
    return {tok.lower() for tok in _WORD_RE.findall(text) if tok.lower() not in _STOPWORDS}


def scan_diff_for_leakage(
    diff_text: str,
    ground_truth_defects: list[dict[str, Any]],
) -> list[str]:
    """Scan added unified-diff lines for leaked defect markers, BUG tokens, or rationale echoes."""
    leaks: list[str] = []
    gt_bug_classes: list[tuple[str, re.Pattern[str]]] = []
    gt_rationale_tokens: list[tuple[str, set[str]]] = []
    for defect in ground_truth_defects or []:
        if not isinstance(defect, dict):
            continue
        bug_class = str(defect.get("bug_class") or "").strip()
        if bug_class:
            spaced = re.escape(bug_class.replace("_", " "))
            raw = re.escape(bug_class)
            gt_bug_classes.append((bug_class, re.compile(rf"\b(?:{raw}|{spaced})\b", re.IGNORECASE)))
        rationale = str(defect.get("evidence_rationale") or "").strip()
        if rationale:
            toks = _significant_tokens(rationale)
            if toks:
                gt_rationale_tokens.append((str(defect.get("id") or "defect"), toks))

    for fpath, lineno, line_text in parse_added_lines(diff_text):
        if _LEAK_TOKEN_RE.search(line_text):
            leaks.append(f"leaked BUG token in added line {fpath}:{lineno}")
            continue

        comment = _extract_comment_text(line_text)
        if not comment:
            continue

        if _LEAK_COMMENT_PHRASE_RE.search(comment):
            leaks.append(f"leaked defect comment marker at {fpath}:{lineno}")
            continue

        matched_gt = False
        for bug_class, pat in gt_bug_classes:
            if pat.search(comment):
                leaks.append(f"leaked ground_truth bug_class ({bug_class}) in comment at {fpath}:{lineno}")
                matched_gt = True
                break
        if matched_gt:
            continue

        comment_tokens = _significant_tokens(comment)
        if not comment_tokens:
            continue
        for defect_id, rat_tokens in gt_rationale_tokens:
            overlap = comment_tokens & rat_tokens
            if len(overlap) >= 4 or (len(overlap) >= 3 and len(overlap) / len(comment_tokens) >= 0.5):
                leaks.append(
                    f"leaked ground_truth explanation ({defect_id}) in comment at {fpath}:{lineno}"
                )
                break

    return leaks


def _validate_v3_bundle(
    cid: str,
    bundle_abs: Path,
    base_sha: str,
    head_sha: str,
    defects: list[dict[str, Any]],
    min_files: int = MIN_V3_REPO_FILES,
) -> list[str]:
    """Enforce v3 provenance (non-packager author), multi-file repo tree, and anti-leak diff gates."""
    errors: list[str] = []
    env = _isolated_subprocess_env()
    with tempfile.TemporaryDirectory(prefix=f"validate-v3-{cid}-") as td:
        tmp_root = Path(td)
        try:
            worktree_dir, diff_text = unpack_bundle_worktree(
                bundle_path=bundle_abs,
                base_sha=base_sha,
                head_sha=head_sha,
                tmp_root=tmp_root,
            )
        except RuntimeError as exc:
            return [f"{cid}: v3 bundle unpack failed: {exc}"]

        # 1. Author/committer provenance check on base_sha and head_sha
        for label, sha in (("base_sha", base_sha), ("head_sha", head_sha)):
            proc = subprocess.run(
                ["git", "-C", str(worktree_dir), "log", "-n", "1", "--format=%an%n%ae%n%cn%n%ce", sha],
                capture_output=True,
                text=True,
                env=env,
            )
            if proc.returncode != 0:
                errors.append(f"{cid}: failed to inspect commit identity for {label} ({sha}): {proc.stderr.strip()}")
                continue
            parts = [line.strip().lower() for line in proc.stdout.splitlines()]
            while len(parts) < 4:
                parts.append("")
            an, ae, cn, ce = parts[:4]
            if an in FORBIDDEN_PACKAGER_AUTHORS or cn in FORBIDDEN_PACKAGER_AUTHORS:
                errors.append(f"{cid}: {label} has forbidden synthetic packager author/committer name")
            if ae in FORBIDDEN_PACKAGER_EMAILS or ce in FORBIDDEN_PACKAGER_EMAILS:
                errors.append(f"{cid}: {label} has forbidden synthetic packager author/committer email")

        # 2. Multi-file repository tree threshold check
        ls_proc = subprocess.run(
            ["git", "-C", str(worktree_dir), "ls-files"],
            capture_output=True,
            text=True,
            env=env,
        )
        if ls_proc.returncode != 0:
            errors.append(f"{cid}: failed to list tracked files in unpacked worktree: {ls_proc.stderr.strip()}")
        else:
            tracked_files = [p for p in ls_proc.stdout.splitlines() if p.strip()]
            if len(tracked_files) < min_files:
                errors.append(
                    f"{cid}: unpacked worktree has only {len(tracked_files)} tracked file(s); "
                    f"v3 requires >= {min_files} files"
                )

        # 3. Anti-leak diff comment scan
        for leak in scan_diff_for_leakage(diff_text, defects):
            errors.append(f"{cid}: {leak}")

    return errors


def validate_corpus_manifest(manifest: dict[str, Any], corpus_dir: Path | None = None) -> list[str]:
    """Validate versioned PR corpus manifest (v1 fixture, v2 bundle, or v3 real-OSS bundle) and return errors."""
    errors: list[str] = []
    if not isinstance(manifest, dict):
        return ["manifest root must be a JSON object"]
    schema_version = manifest.get("schema_version")
    if schema_version not in (1, 2, 3):
        errors.append(f"unsupported schema_version: {schema_version!r}")
        return errors
    if not isinstance(manifest.get("corpus_version"), str) or not manifest["corpus_version"].strip():
        errors.append("corpus_version must be a non-empty string")

    cases = manifest.get("cases")
    if not isinstance(cases, list) or not cases:
        return errors + ["cases must be a non-empty list"]

    required_langs = REQUIRED_LANGUAGES if schema_version == 1 else REQUIRED_LANGUAGES_V2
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
        for sha_key in ("base_sha", "head_sha"):
            sha = case.get(sha_key)
            if not isinstance(sha, str) or not SHA40_RE.match(sha):
                errors.append(f"{cid}: {sha_key} must be a 40-char lowercase hex SHA")
        if case.get("base_sha") == case.get("head_sha"):
            errors.append(f"{cid}: base_sha and head_sha must differ")

        if schema_version == 1:
            diff_fixture = case.get("diff_fixture")
            if not isinstance(diff_fixture, str) or not diff_fixture.strip() or ".." in diff_fixture:
                errors.append(f"{cid}: invalid diff_fixture path {diff_fixture!r}")
            elif corpus_dir is not None:
                fixture_path = (corpus_dir / diff_fixture).resolve()
                if not fixture_path.is_file():
                    errors.append(f"{cid}: missing diff fixture file {fixture_path}")
        else:
            bundle_rel = case.get("bundle_path")
            bundle_sha = case.get("bundle_sha256")
            if not isinstance(bundle_rel, str) or not bundle_rel.strip() or ".." in bundle_rel:
                errors.append(f"{cid}: invalid bundle_path {bundle_rel!r}")
            if not isinstance(bundle_sha, str) or not SHA256_RE.match(bundle_sha):
                errors.append(f"{cid}: bundle_sha256 must be a 64-char lowercase hex SHA-256")
            if (
                corpus_dir is not None
                and isinstance(bundle_rel, str)
                and bundle_rel.strip()
                and ".." not in bundle_rel
                and isinstance(bundle_sha, str)
            ):
                bundle_abs = (corpus_dir / bundle_rel).resolve()
                ok, reason = verify_bundle_sha256(bundle_abs, bundle_sha)
                if not ok:
                    errors.append(f"{cid}: bundle verification failed ({reason}): {bundle_abs}")
                elif (
                    schema_version == 3
                    and isinstance(case.get("base_sha"), str)
                    and SHA40_RE.match(case["base_sha"])
                    and isinstance(case.get("head_sha"), str)
                    and SHA40_RE.match(case["head_sha"])
                    and case["base_sha"] != case["head_sha"]
                ):
                    raw_defects = case.get("ground_truth_defects")
                    errors.extend(
                        _validate_v3_bundle(
                            cid=cid,
                            bundle_abs=bundle_abs,
                            base_sha=case["base_sha"],
                            head_sha=case["head_sha"],
                            defects=raw_defects if isinstance(raw_defects, list) else [],
                        )
                    )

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


def map_manvi_severity(severity: Any, category: str = "", confidence: str = "") -> str | None:
    """Deterministically map Manvi severities (`blocker|major|nit`) into `critical|high|medium|low`."""
    raw = str(severity or "").strip().lower()
    if raw in VALID_SEVERITIES:
        return raw
    if raw == "blocker":
        return "critical"
    if raw == "major":
        cat = str(category or "").strip().lower()
        conf = str(confidence or "").strip().lower()
        if conf == "low" or cat in _MEDIUM_MAJOR_CATEGORIES:
            return "medium"
        return "high"
    if raw == "nit":
        return "low"
    return None


def _adapt_manvi_findings_detailed(
    payload: dict[str, Any],
) -> tuple[list[dict[str, Any]], int, list[str], list[dict[str, Any]]]:
    """Translate `manvi review --json` PRReviewResult into benchmark findings with structured rejection diagnostics."""
    unanchored_ids = {str(fid) for fid in (payload.get("unanchored_findings") or []) if fid}
    review_record = payload.get("review_record") if isinstance(payload.get("review_record"), dict) else {}
    raw_findings = review_record.get("findings")
    if not isinstance(raw_findings, list) or not raw_findings:
        raw_findings = payload.get("comments") if isinstance(payload.get("comments"), list) else []

    adapted: list[dict[str, Any]] = []
    rejected = 0
    reasons: list[str] = []
    rejected_details: list[dict[str, Any]] = []

    def _record_rejection(item: Any, reason: str) -> None:
        nonlocal rejected
        rejected += 1
        reasons.append(reason)
        if not isinstance(item, dict):
            rejected_details.append({"id": None, "raw_path": None, "raw_line": None, "quote": None, "reason": reason})
            return
        raw_loc = item.get("location") or item.get("citation")
        raw_path = item.get("path") or item.get("file") or raw_loc
        raw_line = item.get("line")
        if raw_line is None and isinstance(raw_loc, str):
            m = CITATION_RE.match(raw_loc.strip())
            if m:
                raw_path = m.group(1)
                raw_line = int(m.group(2))
        rejected_details.append(
            {
                "id": item.get("id"),
                "raw_path": raw_path,
                "raw_line": raw_line,
                "quote": item.get("quote"),
                "reason": reason,
            }
        )

    for item in raw_findings:
        if not isinstance(item, dict):
            _record_rejection(item, "finding is not a JSON object")
            continue
        fid = str(item.get("id") or "")
        if fid and fid in unanchored_ids:
            _record_rejection(item, f"unanchored_finding:{fid}")
            continue

        mapped_sev = map_manvi_severity(
            item.get("severity"),
            category=str(item.get("category") or ""),
            confidence=str(item.get("confidence") or ""),
        )
        if mapped_sev is None:
            _record_rejection(item, f"invalid_severity:{item.get('severity')!r}")
            continue

        quote = item.get("quote")
        if not isinstance(quote, str) or not quote.strip():
            _record_rejection(item, "missing_quote_evidence")
            continue

        candidate: dict[str, Any] = {
            "file": item.get("path") or item.get("file"),
            "line": item.get("line"),
            "end_line": item.get("end_line"),
            "citation": item.get("location") or item.get("citation"),
            "severity": mapped_sev,
            "bug_class": str(item.get("category") or "unknown"),
            "evidence_snippet": quote.strip(),
        }
        ok, reason = validate_finding(candidate)
        if not ok:
            _record_rejection(item, reason)
            continue
        fpath, start_line, end_line = _normalize_finding_location(candidate)
        assert fpath is not None and start_line is not None and end_line is not None
        candidate["file"] = fpath
        candidate["line"] = start_line
        candidate["end_line"] = end_line
        candidate["citation"] = f"{fpath}:{start_line}" if start_line == end_line else f"{fpath}:{start_line}-{end_line}"
        adapted.append(candidate)

    return adapted, rejected, reasons, rejected_details


def adapt_manvi_findings(payload: dict[str, Any]) -> tuple[list[dict[str, Any]], int, list[str]]:
    """Translate `manvi review --json` PRReviewResult into benchmark findings with strict citation & quote checks."""
    adapted, rejected, reasons, _ = _adapt_manvi_findings_detailed(payload)
    return adapted, rejected, reasons


def _adapt_prgate_findings_detailed(
    payload: dict[str, Any],
) -> tuple[list[dict[str, Any]], int, list[str], list[dict[str, Any]]]:
    """Translate `devcouncil pr-gate --format json` FindingItem list into benchmark findings with structured diagnostics."""
    raw_findings = payload.get("findings") if isinstance(payload.get("findings"), list) else []
    adapted: list[dict[str, Any]] = []
    rejected = 0
    reasons: list[str] = []
    rejected_details: list[dict[str, Any]] = []

    def _record_rejection(item: Any, reason: str) -> None:
        nonlocal rejected
        rejected += 1
        reasons.append(reason)
        if not isinstance(item, dict):
            rejected_details.append({"id": None, "raw_path": None, "raw_line": None, "quote": None, "reason": reason})
            return
        rejected_details.append(
            {
                "id": item.get("id"),
                "raw_path": item.get("path"),
                "raw_line": item.get("line"),
                "quote": item.get("evidence_redacted") or item.get("message"),
                "reason": reason,
            }
        )

    for item in raw_findings:
        if not isinstance(item, dict):
            _record_rejection(item, "finding is not a JSON object")
            continue
        mapped_sev = map_manvi_severity(item.get("severity"))
        if mapped_sev is None:
            sev_raw = str(item.get("severity") or "").strip().lower()
            mapped_sev = "high" if sev_raw in ("error", "blocking") else "medium" if sev_raw == "warning" else "low"
        evidence = str(item.get("evidence_redacted") or item.get("message") or "").strip()
        candidate: dict[str, Any] = {
            "file": item.get("path"),
            "line": item.get("line"),
            "severity": mapped_sev,
            "bug_class": str(item.get("gap_type") or "prgate"),
            "evidence_snippet": evidence,
        }
        ok, reason = validate_finding(candidate)
        if not ok:
            _record_rejection(item, reason)
            continue
        fpath, start_line, end_line = _normalize_finding_location(candidate)
        assert fpath is not None and start_line is not None and end_line is not None
        candidate["file"] = fpath
        candidate["line"] = start_line
        candidate["end_line"] = end_line
        adapted.append(candidate)

    return adapted, rejected, reasons, rejected_details


def adapt_prgate_findings(payload: dict[str, Any]) -> tuple[list[dict[str, Any]], int, list[str]]:
    """Translate `devcouncil pr-gate --format json` FindingItem list into benchmark findings."""
    adapted, rejected, reasons, _ = _adapt_prgate_findings_detailed(payload)
    return adapted, rejected, reasons


def adapt_dcverify_findings(payload: dict[str, Any]) -> tuple[list[dict[str, Any]], int, list[str]]:
    """Translate `dcverify check` WireFinding list into benchmark findings."""
    raw_findings = payload.get("findings") if isinstance(payload.get("findings"), list) else []
    adapted: list[dict[str, Any]] = []
    rejected = 0
    reasons: list[str] = []

    for item in raw_findings:
        if not isinstance(item, dict):
            rejected += 1
            reasons.append("finding is not a JSON object")
            continue
        mapped_sev = map_manvi_severity(item.get("severity"))
        if mapped_sev is None:
            sev_raw = str(item.get("severity") or "").strip().lower()
            mapped_sev = "high" if sev_raw in ("error", "blocking") else "medium" if sev_raw in ("warning", "advisory") else "low"
        evidence = str(item.get("evidence_snippet") or item.get("evidence") or item.get("message") or "").strip()
        candidate: dict[str, Any] = {
            "file": item.get("file") or item.get("path"),
            "line": item.get("line"),
            "end_line": item.get("end_line"),
            "severity": mapped_sev,
            "bug_class": str(item.get("bug_class") or item.get("gate") or "dcverify"),
            "evidence_snippet": evidence,
        }
        ok, reason = validate_finding(candidate)
        if not ok:
            rejected += 1
            reasons.append(reason)
            continue
        fpath, start_line, end_line = _normalize_finding_location(candidate)
        assert fpath is not None and start_line is not None and end_line is not None
        candidate["file"] = fpath
        candidate["line"] = start_line
        candidate["end_line"] = end_line
        adapted.append(candidate)

    return adapted, rejected, reasons


def _validate_loopback_url(url: str) -> str:
    """Validate that a local model endpoint uses http(s) on a strict loopback host."""
    cleaned = url.strip()
    if not cleaned:
        raise ValueError("local model base_url must not be empty")
    parsed = urllib.parse.urlparse(cleaned)
    if parsed.scheme not in ("http", "https"):
        raise ValueError(f"local model base_url must use http/https scheme (got {parsed.scheme!r})")
    host = (parsed.hostname or "").strip().lower()
    if not host:
        raise ValueError(f"local model base_url missing host: {cleaned!r}")
    if host != "localhost":
        try:
            addr = ipaddress.ip_address(host)
        except ValueError as exc:
            raise ValueError(f"local model base_url host {host!r} is not a loopback address") from exc
        if not addr.is_loopback:
            raise ValueError(f"local model base_url host {host!r} is not loopback (refusing outbound egress)")
    return cleaned


def _write_manvi_local_config(
    sandbox_home: Path,
    *,
    base_url: str,
    model: str,
    context_window: int,
) -> tuple[Path, dict[str, str]]:
    """Write an isolated loopback Manvi user config.yaml inside sandbox_home.

    Manvi's `loadUserConfig` (`Manvi/manvi/cmd/manvi/tiers.go`) allows only
    operator-scope keys (`llm.local.base_url`, `llm.local.model`, etc.) in the
    user config file; `llm.local.context_window` is passed via environment
    (`MANVI_LLM_LOCAL_CONTEXT_WINDOW`).
    """
    validated_url = _validate_loopback_url(base_url)
    if context_window <= 0:
        raise ValueError(f"manvi local context_window must be > 0 (got {context_window})")

    xdg_config_home = sandbox_home / ".config"
    config_dir = xdg_config_home / "manvi"
    config_dir.mkdir(parents=True, exist_ok=True)
    config_path = config_dir / "config.yaml"

    lines = [f"llm.local.base_url: {validated_url}"]
    if model.strip():
        lines.append(f"llm.local.model: {model.strip()}")
    config_path.write_text("\n".join(lines) + "\n", encoding="utf-8")
    os.chmod(config_path, 0o600)

    extra_env = {
        "XDG_CONFIG_HOME": str(xdg_config_home),
        "MANVI_USER_CONFIG": str(config_path),
        "MANVI_LLM_LOCAL_CONTEXT_WINDOW": str(context_window),
        "MANVI_PR_REVIEW_ALLOW_EGRESS": "",
    }
    return config_path, extra_env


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
        "provenance": {
            "provider": "fixture_replay",
            "endpoint_class": "fixture_replay",
            "resolved_endpoint": "fixture_replay",
            "models_used": [],
            "attested": False,
        },
        **scored,
    }


_COMMIT_RE = re.compile(r"\b([0-9a-f]{7,40}(?:-dirty)?)\b")


def _probe_manvi_version(manvi_bin: str, timeout_s: float = 5.0) -> dict[str, Any]:
    """Probe `manvi version --json` offline without failing the benchmark if absent."""
    resolved = shutil.which(manvi_bin) if not os.path.sep in manvi_bin else (manvi_bin if os.path.isfile(manvi_bin) else None)
    base: dict[str, Any] = {
        "binary": manvi_bin,
        "resolved_path": os.path.abspath(resolved) if resolved else None,
        "version": None,
        "commit": None,
        "source": "probe",
        "probe_ok": False,
    }
    if not resolved:
        return base
    try:
        proc = subprocess.run(
            [resolved, "version", "--json"],
            capture_output=True,
            text=True,
            timeout=timeout_s,
            env=_isolated_subprocess_env(),
        )
    except (OSError, subprocess.TimeoutExpired):
        return base
    if proc.returncode != 0:
        return base
    try:
        data = json.loads(proc.stdout)
        if isinstance(data, dict):
            ver = str(data.get("version") or "").strip() or None
            rev = str(data.get("revision") or "").strip() or None
            tree = str(data.get("tree_state") or "").strip()
            if rev and tree == "modified" and not rev.endswith("-dirty"):
                rev = f"{rev}-dirty"
            base["version"] = ver
            base["commit"] = rev
            base["probe_ok"] = True
            return base
    except ValueError:
        pass
    first_line = (proc.stdout.strip() or proc.stderr.strip()).splitlines()
    if first_line:
        base["version"] = first_line[0].strip()
        base["probe_ok"] = True
    return base


def _probe_cli_version(
    binary_path: str,
    arg_candidates: tuple[tuple[str, ...], ...] = (("--version",), ("version",)),
    timeout_s: float = 5.0,
) -> dict[str, Any]:
    """Probe a local CLI binary for its version/commit string."""
    if not binary_path:
        return {"binary": None, "resolved_path": None, "version": None, "commit": None, "probe_ok": False}
    resolved = shutil.which(binary_path) if os.path.sep not in binary_path else (binary_path if os.path.isfile(binary_path) else None)
    info: dict[str, Any] = {
        "binary": binary_path,
        "resolved_path": os.path.abspath(resolved) if resolved else None,
        "version": None,
        "commit": None,
        "probe_ok": False,
    }
    if not resolved:
        return info
    env = _isolated_subprocess_env()
    for args in arg_candidates:
        try:
            proc = subprocess.run([resolved, *args], capture_output=True, text=True, timeout=timeout_s, env=env)
        except (OSError, subprocess.TimeoutExpired):
            continue
        text = (proc.stdout.strip() or proc.stderr.strip()).strip()
        if proc.returncode == 0 and text:
            first_line = text.splitlines()[0].strip()
            info["version"] = first_line
            m = _COMMIT_RE.search(text)
            if m:
                info["commit"] = m.group(1)
            info["probe_ok"] = True
            return info
    return info


def _collect_binary_versions(args: argparse.Namespace) -> dict[str, dict[str, Any]]:
    """Collect probed binary version metadata for Manvi, DevCouncil, DevMap, dcverify, and Lappi-PR."""
    if args.mode != "live":
        return {}
    return {
        "manvi": _probe_manvi_version(args.manvi_bin),
        "devcouncil": _probe_cli_version(args.devcouncil_bin, (("version",), ("--version",))),
        "devmap": _probe_cli_version(args.devmap_bin, (("--version",), ("version",))) if args.devmap_bin else {
            "binary": None,
            "resolved_path": None,
            "version": None,
            "commit": None,
            "probe_ok": False,
        },
        "dcverify": _probe_cli_version(args.dcverify_bin, (("--version",), ("version",))),
        "lappi_pr": {
            "socket": args.lappi_socket or None,
            "version": None,
            "commit": None,
            "backend": None,
        },
    }


def _extract_manvi_record_provenance(
    payload: dict[str, Any],
    *,
    configured_provider: str,
    configured_endpoint: str,
    configured_model: str,
    configured_context_window: int,
    binary_versions: dict[str, dict[str, Any]] | None = None,
) -> dict[str, Any]:
    """Extract attested Manvi provenance from PRReviewResult JSON."""
    attestation = payload.get("attestation") if isinstance(payload.get("attestation"), dict) else {}
    provider_obj = payload.get("provider") if isinstance(payload.get("provider"), dict) else {}

    att_sig = str(attestation.get("signature") or "").strip()
    att_version = str(attestation.get("manvi_version") or "").strip()
    att_commit = str(attestation.get("manvi_commit") or "").strip()
    att_provider = str(attestation.get("provider_name") or "").strip()
    att_ep_class = str(attestation.get("endpoint_class") or "").strip()
    att_endpoint = str(attestation.get("resolved_endpoint") or "").strip()
    att_models = attestation.get("models_used") if isinstance(attestation.get("models_used"), list) else None

    manvi_version = att_version or str(payload.get("manvi_version") or "").strip() or None
    manvi_commit = att_commit or str(payload.get("manvi_commit") or "").strip() or None
    provider_name = att_provider or str(provider_obj.get("name") or "").strip() or str(configured_provider or "").strip() or None
    endpoint_class = att_ep_class or str(provider_obj.get("endpoint_class") or "").strip() or None
    resolved_endpoint = att_endpoint or str(provider_obj.get("resolved_endpoint") or "").strip() or None

    raw_models = att_models if att_models is not None else provider_obj.get("models_used")
    models_used = sorted({str(m).strip() for m in (raw_models or []) if str(m).strip()}) if isinstance(raw_models, list) else []

    attested = bool(att_sig and att_version and att_commit and att_endpoint)
    prov: dict[str, Any] = {
        "manvi_version": manvi_version,
        "manvi_commit": manvi_commit,
        "provider": provider_name,
        "endpoint_class": endpoint_class,
        "resolved_endpoint": resolved_endpoint,
        "models_used": models_used,
        "attested": attested,
        "attestation_key_id": str(attestation.get("key_id") or "").strip() or None,
        "attestation_schema": str(attestation.get("schema") or "").strip() or None,
        "configured_provider": configured_provider,
        "configured_endpoint": configured_endpoint if str(configured_provider or "").strip().lower() == "local" else None,
        "configured_model": configured_model or None,
        "configured_context_window": configured_context_window if str(configured_provider or "").strip().lower() == "local" else None,
    }
    if binary_versions:
        for tool_key in ("devcouncil", "devmap", "dcverify"):
            info = binary_versions.get(tool_key)
            if isinstance(info, dict) and info.get("version"):
                prov[f"{tool_key}_version"] = info.get("version")
    return prov


def _make_error_record(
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
        "findings_count": 0,
        "tp": 0,
        "fp": 0,
        "fn": 0,
        "severity_matches": 0,
        "rejected_findings": 0,
        "rejection_reasons": [],
        "matched_defect_ids": [],
    }


def _run_live_manvi(
    arm: str,
    manvi_bin: str,
    worktree_dir: Path,
    case: dict[str, Any],
    rep: int,
    rng_seed: int,
    timeout_s: float,
    sandbox_home: Path,
    manvi_provider: str = "local",
    no_devmap: bool = False,
    no_devcouncil: bool = False,
    manvi_local_base_url: str = "http://127.0.0.1:8000/v1",
    manvi_local_model: str = "",
    manvi_local_context_window: int = 32768,
    devmap_bin: str | None = None,
    dcverify_bin: str | None = None,
    devcouncil_bin: str | None = None,
    binary_versions: dict[str, dict[str, Any]] | None = None,
) -> dict[str, Any]:
    """Invoke live `manvi review --json` inside an isolated sandbox with zero regex fallback."""
    t0 = time.perf_counter()
    cmd = [
        manvi_bin,
        "review",
        "--checkout",
        str(worktree_dir),
        "--base",
        case["base_sha"],
        "--head",
        case["head_sha"],
        "--json",
        "--timeout",
        f"{max(1, int(math.ceil(timeout_s)))}s",
    ]
    if no_devmap:
        cmd.append("--no-devmap")
    if no_devcouncil:
        cmd.append("--no-devcouncil")

    extra_env: dict[str, str] = {
        "MANVI_PR_REVIEW_PROVIDER": manvi_provider,
        "MANVI_PR_REVIEW_ALLOW_EGRESS": "",
    }
    if str(manvi_provider or "").strip().lower() == "local":
        try:
            _, local_env = _write_manvi_local_config(
                sandbox_home=sandbox_home,
                base_url=manvi_local_base_url,
                model=manvi_local_model,
                context_window=manvi_local_context_window,
            )
            extra_env.update(local_env)
        except ValueError as exc:
            return _make_error_record(
                arm=arm,
                execution_mode="live",
                case=case,
                rep=rep,
                rng_seed=rng_seed,
                status="infra_error",
                stop_reason="error:NonLoopbackLocalEndpoint",
                errors=[str(exc)],
                elapsed_s=time.perf_counter() - t0,
            )
    if devmap_bin and os.path.isfile(devmap_bin):
        extra_env["MANVI_MAP_BINARY"] = os.path.abspath(devmap_bin)
    if dcverify_bin and os.path.isfile(dcverify_bin):
        extra_env["MANVI_VERIFY_BINARY"] = os.path.abspath(dcverify_bin)
    if devcouncil_bin and os.path.isfile(devcouncil_bin):
        extra_env["MANVI_DEVCOUNCIL_BINARY"] = os.path.abspath(devcouncil_bin)

    env = _isolated_subprocess_env(
        extra_env=extra_env,
        sandbox_home=sandbox_home,
    )
    try:
        proc = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout_s, env=env)
    except subprocess.TimeoutExpired:
        return _make_error_record(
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
    except FileNotFoundError as exc:
        return _make_error_record(
            arm=arm,
            execution_mode="live",
            case=case,
            rep=rep,
            rng_seed=rng_seed,
            status="infra_error",
            stop_reason="error:BinaryNotFound",
            errors=[str(exc)],
            elapsed_s=time.perf_counter() - t0,
        )
    except OSError as exc:
        return _make_error_record(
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
    # Manvi exit codes: 0 (no_concerns_found), 10 (changes_required), 11 (needs_review)
    if proc.returncode not in (0, 10, 11):
        return _make_error_record(
            arm=arm,
            execution_mode="live",
            case=case,
            rep=rep,
            rng_seed=rng_seed,
            status="infra_error",
            stop_reason=f"error:ExitCode{proc.returncode}",
            errors=[proc.stderr.strip() or f"manvi review exited with {proc.returncode}"],
            elapsed_s=elapsed_s,
        )

    try:
        payload = json.loads(proc.stdout)
        if not isinstance(payload, dict):
            raise ValueError("PRReviewResult JSON must be an object")
    except ValueError as exc:
        return _make_error_record(
            arm=arm,
            execution_mode="live",
            case=case,
            rep=rep,
            rng_seed=rng_seed,
            status="infra_error",
            stop_reason="error:InvalidJSON",
            errors=[f"manvi review invalid JSON: {exc}"],
            elapsed_s=elapsed_s,
        )

    adapted, pre_rejected, pre_reasons, rejected_details = _adapt_manvi_findings_detailed(payload)
    scored = score_pr_findings(adapted, case["ground_truth_defects"])
    scored["rejected_findings"] += pre_rejected
    scored["rejection_reasons"] = pre_reasons + list(scored["rejection_reasons"])

    degraded_entries = [d for d in (payload.get("degraded") or []) if isinstance(d, dict)]
    degraded_checks = [
        str(d.get("code") or d.get("detail") or "degraded") for d in degraded_entries
    ]
    is_degraded = len(degraded_entries) > 0

    budget = payload.get("budget") if isinstance(payload.get("budget"), dict) else {}
    tokens_used = int(budget.get("input_tokens", 0) or 0) + int(budget.get("output_tokens", 0) or 0)
    review_nano = budget.get("review_nano_usd")
    cost_usd = 0.0 if (budget.get("unpriced") or review_nano is None) else float(review_nano) / 1e9
    provenance = _extract_manvi_record_provenance(
        payload,
        configured_provider=manvi_provider,
        configured_endpoint=manvi_local_base_url,
        configured_model=manvi_local_model,
        configured_context_window=manvi_local_context_window,
        binary_versions=binary_versions,
    )

    return {
        "arm": arm,
        "execution_mode": "live",
        "case_id": case["id"],
        "language": case["language"],
        "category": case["category"],
        "rep": rep,
        "seed": rng_seed + rep,
        "status": "ok",
        "stop_reason": "ok_degraded" if is_degraded else "ok",
        "errors": [],
        "degraded": is_degraded,
        "degraded_count": len(degraded_entries),
        "degraded_checks": degraded_checks,
        "degraded_details": degraded_entries,
        "tokens_used": max(1, tokens_used),
        "wall_clock_latency_s": round(elapsed_s, 6),
        "cost_usd": round(cost_usd, 8),
        "raw_findings_count": len(adapted) + pre_rejected,
        "findings_count": len(adapted),
        "rejected_finding_details": rejected_details,
        "provenance": provenance,
        **scored,
    }


def _run_live_prgate(
    devcouncil_bin: str,
    worktree_dir: Path,
    case: dict[str, Any],
    rep: int,
    rng_seed: int,
    timeout_s: float,
    sandbox_home: Path,
    devmap_bin: str | None = None,
    dcverify_bin: str | None = None,
    binary_versions: dict[str, dict[str, Any]] | None = None,
) -> dict[str, Any]:
    """Invoke live `devcouncil pr-gate --format json` over pinned base/head SHAs."""
    t0 = time.perf_counter()
    cmd = [
        devcouncil_bin,
        "pr-gate",
        "--repo",
        str(worktree_dir),
        "--base",
        case["base_sha"],
        "--head",
        case["head_sha"],
        "--format",
        "json",
        "--mode",
        "advisory",
        "--check-collisions=false",
        "--timeout",
        f"{max(1, int(math.ceil(timeout_s)))}s",
    ]
    if devmap_bin:
        cmd.extend(["--devmap", devmap_bin])
    if dcverify_bin:
        cmd.extend(["--dcverify", dcverify_bin])

    env = _isolated_subprocess_env(sandbox_home=sandbox_home)
    try:
        proc = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout_s, env=env)
    except subprocess.TimeoutExpired:
        return _make_error_record(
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
    except FileNotFoundError as exc:
        return _make_error_record(
            arm="devcouncil_prgate",
            execution_mode="live",
            case=case,
            rep=rep,
            rng_seed=rng_seed,
            status="infra_error",
            stop_reason="error:BinaryNotFound",
            errors=[str(exc)],
            elapsed_s=time.perf_counter() - t0,
        )
    except OSError as exc:
        return _make_error_record(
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
    # pr-gate exit codes: 0 (passed), 1 (blocked), 2 (error/degraded), 64 (usage).
    # In `--mode advisory`, exit code 2 with valid JSON and error_code == "degraded"
    # still emits advisory findings that must be scored while recording degradation metadata.
    if proc.returncode not in (0, 1, 2):
        return _make_error_record(
            arm="devcouncil_prgate",
            execution_mode="live",
            case=case,
            rep=rep,
            rng_seed=rng_seed,
            status="infra_error",
            stop_reason=f"error:ExitCode{proc.returncode}",
            errors=[proc.stderr.strip() or proc.stdout.strip() or f"pr-gate exit {proc.returncode}"],
            elapsed_s=elapsed_s,
        )

    try:
        payload = json.loads(proc.stdout)
        if not isinstance(payload, dict):
            raise ValueError("pr-gate JSON must be an object")
    except ValueError as exc:
        if proc.returncode == 2:
            return _make_error_record(
                arm="devcouncil_prgate",
                execution_mode="live",
                case=case,
                rep=rep,
                rng_seed=rng_seed,
                status="infra_error",
                stop_reason="error:ExitCode2",
                errors=[proc.stderr.strip() or proc.stdout.strip() or f"pr-gate invalid JSON: {exc}"],
                elapsed_s=elapsed_s,
            )
        return _make_error_record(
            arm="devcouncil_prgate",
            execution_mode="live",
            case=case,
            rep=rep,
            rng_seed=rng_seed,
            status="infra_error",
            stop_reason="error:InvalidJSON",
            errors=[f"pr-gate invalid JSON: {exc}"],
            elapsed_s=elapsed_s,
        )

    outcome = str(payload.get("outcome") or "").lower()
    error_code = str(payload.get("error_code") or "").lower()
    is_degraded_advisory = error_code == "degraded" and str(payload.get("mode") or "advisory").lower() == "advisory"

    if (proc.returncode == 2 or outcome == "error") and not is_degraded_advisory:
        return _make_error_record(
            arm="devcouncil_prgate",
            execution_mode="live",
            case=case,
            rep=rep,
            rng_seed=rng_seed,
            status="infra_error",
            stop_reason=f"error:PRGateError:{error_code or f'ExitCode{proc.returncode}'}",
            errors=[
                str(d.get("message", "")) for d in (payload.get("degraded") or []) if isinstance(d, dict)
            ]
            or [proc.stderr.strip() or f"pr-gate outcome={outcome or 'error'} exit={proc.returncode}"],
            elapsed_s=elapsed_s,
        )

    degraded_entries = [d for d in (payload.get("degraded") or []) if isinstance(d, dict)]
    summary_obj = payload.get("summary") if isinstance(payload.get("summary"), dict) else {}
    degraded_count = int(summary_obj.get("degraded", len(degraded_entries)) or len(degraded_entries))
    degraded_checks = [
        str(d.get("code") or d.get("check") or d.get("message") or "degraded") for d in degraded_entries
    ]
    is_degraded = is_degraded_advisory or degraded_count > 0 or len(degraded_checks) > 0
    shallow_degraded_checks = sorted({c for c in degraded_checks if c in _SHALLOW_BUNDLE_DEGRADED_CODES})

    adapted, pre_rejected, pre_reasons, rejected_details = _adapt_prgate_findings_detailed(payload)
    scored = score_pr_findings(adapted, case["ground_truth_defects"])
    scored["rejected_findings"] += pre_rejected
    scored["rejection_reasons"] = pre_reasons + list(scored["rejection_reasons"])

    prgate_prov: dict[str, Any] = {
        "provider": "devcouncil_prgate",
        "endpoint_class": "local_binary",
        "resolved_endpoint": "local_binary",
        "models_used": [],
        "attested": False,
        "devcouncil_version": (binary_versions or {}).get("devcouncil", {}).get("version"),
        "devcouncil_commit": (binary_versions or {}).get("devcouncil", {}).get("commit"),
        "devmap_version": (binary_versions or {}).get("devmap", {}).get("version"),
        "dcverify_version": (binary_versions or {}).get("dcverify", {}).get("version"),
    }

    return {
        "arm": "devcouncil_prgate",
        "execution_mode": "live",
        "case_id": case["id"],
        "language": case["language"],
        "category": case["category"],
        "rep": rep,
        "seed": rng_seed + rep,
        "status": "ok",
        "stop_reason": "ok_degraded" if is_degraded else "ok",
        "errors": [],
        "degraded": is_degraded,
        "degraded_count": degraded_count,
        "degraded_checks": degraded_checks,
        "degraded_details": degraded_entries,
        "shallow_bundle_degraded": bool(shallow_degraded_checks),
        "shallow_bundle_degraded_checks": shallow_degraded_checks,
        "tokens_used": 1,
        "wall_clock_latency_s": round(elapsed_s, 6),
        "cost_usd": 0.0,
        "raw_findings_count": len(adapted) + pre_rejected,
        "findings_count": len(adapted),
        "rejected_finding_details": rejected_details,
        "provenance": prgate_prov,
        **scored,
    }


def _split_diff_by_file(diff_text: str) -> list[tuple[str, str]]:
    """Split unified diff into per-file sections formatted as `file: <path>\\n\\n<hunks>`."""
    sections: list[tuple[str, list[str]]] = []
    current_path: str | None = None
    current_lines: list[str] = []

    for line in diff_text.splitlines():
        if line.startswith("diff --git "):
            if current_path is not None:
                sections.append((current_path, current_lines))
            current_path = None
            current_lines = []
            continue
        if line.startswith("+++ b/"):
            current_path = line[6:].strip()
            continue
        if current_path is not None and (
            line.startswith("@@ ") or line.startswith("+") or line.startswith("-") or line.startswith(" ")
        ):
            current_lines.append(line)

    if current_path is not None:
        sections.append((current_path, current_lines))

    out: list[tuple[str, str]] = []
    for path, lines in sections[:_LAPPI_MAX_FILES_PER_RUN]:
        if lines:
            out.append((path, f"file: {path}\n\n" + "\n".join(lines) + "\n"))
    return out


def _query_lappi_socket(
    socket_path: str,
    file_path: str,
    context_text: str,
    timeout_s: float,
) -> tuple[str, dict[str, Any]]:
    """Send one `code.defect_class` JSON-line request over the external Lappi Unix socket.

    Matches `DevCouncil/backend/go_orchestrator/devcouncil/lappi/request.go` and `client.go`.
    Returns (reading, details) where reading is one of:
      model_answered | model_abstained | request_refused | backend_failed | unavailable
    """
    if not socket_path or not os.path.exists(socket_path):
        return "unavailable", {"kind": "socket_not_found"}

    ctx_bytes = context_text.encode("utf-8")
    req_obj = {
        "schema_version": 1,
        "task": _LAPPI_DEFECT_CLASS_TASK,
        "context_b64": base64.b64encode(ctx_bytes).decode("ascii"),
        "context_len": len(ctx_bytes),
        "question": _LAPPI_DEFECT_CLASS_QUESTION,
        "slots": [
            {"name": "defect_class", "type": "choice", "options": list(_LAPPI_DEFECT_CLASS_OPTIONS)},
            {"name": "defect_span", "type": "span"},
        ],
        "route": "generic",
        "example_id": f"devcouncil:{_LAPPI_DEFECT_CLASS_TASK}:{uuid.uuid4().hex}",
        "metadata": {},
    }
    raw_req = (json.dumps(req_obj) + "\n").encode("utf-8")
    if len(raw_req) > _LAPPI_MAX_PAYLOAD_BYTES:
        return "unavailable", {"kind": "request_over_cap"}

    sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    sock.settimeout(min(max(0.1, timeout_s), 10.0))
    try:
        sock.connect(socket_path)
        sock.sendall(raw_req)
        buf = bytearray()
        while not buf.endswith(b"\n"):
            chunk = sock.recv(65536)
            if not chunk:
                break
            buf.extend(chunk)
            if len(buf) > _LAPPI_MAX_PAYLOAD_BYTES:
                return "unavailable", {"kind": "reply_over_cap"}
    except socket.timeout:
        return "unavailable", {"kind": "deadline"}
    except ConnectionRefusedError:
        return "unavailable", {"kind": "connect_refused"}
    except OSError:
        return "unavailable", {"kind": "connect_refused"}
    finally:
        sock.close()

    if not buf:
        return "unavailable", {"kind": "closed_without_reply"}
    try:
        reply = json.loads(buf.decode("utf-8"))
        if not isinstance(reply, dict):
            return "unavailable", {"kind": "reply_unparseable"}
    except ValueError:
        return "unavailable", {"kind": "reply_unparseable"}

    status = str(reply.get("status") or "").lower()
    if status == "refused":
        return "request_refused", {"kind": str(reply.get("kind") or "refused")}
    if status == "error":
        return "backend_failed", {"kind": str(reply.get("kind") or "error")}
    if status != "ok":
        return "unavailable", {"kind": "reply_unparseable"}

    slots = reply.get("slots") if isinstance(reply.get("slots"), dict) else {}
    dc_slot = slots.get("defect_class") if isinstance(slots.get("defect_class"), dict) else {}
    if dc_slot.get("degraded") or dc_slot.get("noul") or dc_slot.get("value") is None:
        return "model_abstained", {"slots": slots, "backend": reply.get("backend", "")}
    return "model_answered", {"slots": slots, "backend": reply.get("backend", ""), "file": file_path}


def _run_live_lappi_first_pass(
    arm: str,
    lappi_socket: str,
    case: dict[str, Any],
    diff_text: str,
    rep: int,
    rng_seed: int,
    timeout_s: float,
) -> tuple[dict[str, Any], bool]:
    """Run external Lappi-PR first-pass decision contract over diff sections.

    Returns (record, escalated). Never re-implements the decision model in-repo.
    """
    t0 = time.perf_counter()
    sections = _split_diff_by_file(diff_text)
    if not sections:
        elapsed_s = time.perf_counter() - t0
        return (
            _make_error_record(
                arm=arm,
                execution_mode="live",
                case=case,
                rep=rep,
                rng_seed=rng_seed,
                status="infra_error",
                stop_reason="error:EmptyDiff",
                errors=["No diff sections found for Lappi-PR"],
                elapsed_s=elapsed_s,
            ),
            False,
        )

    added_by_file: dict[str, list[tuple[int, str]]] = {}
    for fpath, lineno, text in parse_added_lines(diff_text):
        added_by_file.setdefault(fpath, []).append((lineno, text))

    escalated = False
    findings: list[dict[str, Any]] = []
    for fpath, ctx_text in sections:
        reading, details = _query_lappi_socket(lappi_socket, fpath, ctx_text, timeout_s=timeout_s)
        if reading in ("unavailable", "backend_failed", "request_refused"):
            elapsed_s = time.perf_counter() - t0
            kind = details.get("kind", reading)
            status = "timeout" if kind == "deadline" else "infra_error"
            stop_reason = "wall_timeout" if kind == "deadline" else f"error:LappiUnavailable:{kind}"
            return (
                _make_error_record(
                    arm=arm,
                    execution_mode="live",
                    case=case,
                    rep=rep,
                    rng_seed=rng_seed,
                    status=status,
                    stop_reason=stop_reason,
                    errors=[f"Lappi-PR {reading}: {kind}"],
                    elapsed_s=elapsed_s,
                ),
                False,
            )
        if reading == "model_abstained":
            escalated = True
            continue

        slots = details.get("slots", {})
        dc_slot = slots.get("defect_class", {})
        defect_class = str(dc_slot.get("value") or "").lower()
        if defect_class != "clean":
            escalated = True
            span_slot = slots.get("defect_span", {})
            span_val = span_slot.get("value") if isinstance(span_slot, dict) else None
            file_added = added_by_file.get(fpath, [])
            if isinstance(span_val, dict) and isinstance(span_val.get("start_line"), int) and span_val["start_line"] >= 1:
                start_line = int(span_val["start_line"])
                end_line = int(span_val.get("end_line") or start_line)
                snippet = next((txt for ln, txt in file_added if ln == start_line), None)
                if not snippet and file_added:
                    start_line = file_added[0][0]
                    end_line = max(end_line, start_line)
                    snippet = file_added[0][1]
            elif file_added:
                start_line = file_added[0][0]
                end_line = start_line
                snippet = file_added[0][1]
            else:
                start_line, end_line, snippet = 1, 1, f"lappi defect_class={defect_class}"
            findings.append(
                {
                    "file": fpath,
                    "line": start_line,
                    "end_line": max(start_line, end_line),
                    "severity": "high" if defect_class == "logic" else "medium",
                    "bug_class": defect_class,
                    "evidence_snippet": (snippet or f"lappi:{defect_class}").strip(),
                }
            )

    elapsed_s = time.perf_counter() - t0
    has_defects = len(case["ground_truth_defects"]) > 0
    first_pass_missed = (not escalated) and has_defects
    scored = score_pr_findings(findings, case["ground_truth_defects"])

    rec = {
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
        "findings_count": len(findings),
        "first_pass_escalated": escalated,
        "first_pass_missed": first_pass_missed,
        "provenance": {
            "provider": "lappi-pr",
            "endpoint_class": "loopback",
            "resolved_endpoint": lappi_socket or "lappi-pr",
            "models_used": ["lappi-pr"],
            "lappi_socket": lappi_socket or None,
            "attested": False,
        },
        **scored,
    }
    return rec, escalated


def _run_live_lappi_plus_manvi(
    lappi_socket: str,
    manvi_bin: str,
    worktree_dir: Path,
    case: dict[str, Any],
    diff_text: str,
    rep: int,
    rng_seed: int,
    timeout_s: float,
    sandbox_home: Path,
    manvi_provider: str = "local",
    manvi_local_base_url: str = "http://127.0.0.1:8000/v1",
    manvi_local_model: str = "",
    manvi_local_context_window: int = 32768,
    devmap_bin: str | None = None,
    dcverify_bin: str | None = None,
    devcouncil_bin: str | None = None,
    binary_versions: dict[str, dict[str, Any]] | None = None,
) -> dict[str, Any]:
    """Run Lappi-PR first pass; escalate to live `manvi_full` only when Lappi does not clear the PR."""
    lappi_rec, escalated = _run_live_lappi_first_pass(
        arm="lappi_pr_plus_manvi_full",
        lappi_socket=lappi_socket,
        case=case,
        diff_text=diff_text,
        rep=rep,
        rng_seed=rng_seed,
        timeout_s=timeout_s,
    )
    if lappi_rec["status"] != "ok":
        return lappi_rec

    if not escalated:
        # Short-circuited as clean by Lappi-PR; 0 findings emitted, any real defects are FN + first-pass miss.
        return lappi_rec

    manvi_rec = _run_live_manvi(
        arm="lappi_pr_plus_manvi_full",
        manvi_bin=manvi_bin,
        worktree_dir=worktree_dir,
        case=case,
        rep=rep,
        rng_seed=rng_seed,
        timeout_s=timeout_s,
        sandbox_home=sandbox_home,
        manvi_provider=manvi_provider,
        manvi_local_base_url=manvi_local_base_url,
        manvi_local_model=manvi_local_model,
        manvi_local_context_window=manvi_local_context_window,
        devmap_bin=devmap_bin,
        dcverify_bin=dcverify_bin,
        devcouncil_bin=devcouncil_bin,
        binary_versions=binary_versions,
    )
    manvi_rec["wall_clock_latency_s"] = round(
        float(lappi_rec["wall_clock_latency_s"]) + float(manvi_rec["wall_clock_latency_s"]), 6
    )
    manvi_rec["first_pass_escalated"] = True
    manvi_rec["first_pass_missed"] = False
    if isinstance(manvi_rec.get("provenance"), dict):
        manvi_rec["provenance"]["lappi_socket"] = lappi_socket or None
    return manvi_rec


def _run_live_dcverify(
    dcverify_bin: str,
    case: dict[str, Any],
    diff_text: str,
    rep: int,
    rng_seed: int,
    timeout_s: float,
    worktree_dir: Path | None = None,
    sandbox_home: Path | None = None,
    binary_versions: dict[str, dict[str, Any]] | None = None,
) -> dict[str, Any]:
    """Invoke live `dcverify check` subprocess and classify timeouts/infra failures explicitly.

    Note on v3 corpus recall: `dcverify check --root <worktree>` reads the unified diff on stdin
    and executes deterministic rigor/hygiene gates (`scan_secrets`, `detect_stubs_report`,
    `detect_runner_hijack_with`, `detect_lean_tcb_report_with_root`, `scan_binary_paths`, and
    `substance::measure`). It legitimately emits 0 findings on the 15 v3 real-OSS PR cases
    because those cases contain semantic/logic/security defects rather than secrets, stubs,
    skipped/assert-free tests, runner hijacks, or Lean 4 TCB holes.
    """
    t0 = time.perf_counter()
    root_arg = str(worktree_dir) if worktree_dir is not None else "."
    env = _isolated_subprocess_env(sandbox_home=sandbox_home)
    try:
        proc = subprocess.run(
            [dcverify_bin, "check", "--root", root_arg],
            input=diff_text,
            capture_output=True,
            text=True,
            timeout=timeout_s,
            env=env,
        )
    except subprocess.TimeoutExpired:
        return _make_error_record(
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
    except FileNotFoundError as exc:
        return _make_error_record(
            arm="devcouncil_dcverify",
            execution_mode="live",
            case=case,
            rep=rep,
            rng_seed=rng_seed,
            status="infra_error",
            stop_reason="error:BinaryNotFound",
            errors=[str(exc)],
            elapsed_s=time.perf_counter() - t0,
        )
    except OSError as exc:
        return _make_error_record(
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
        return _make_error_record(
            arm="devcouncil_dcverify",
            execution_mode="live",
            case=case,
            rep=rep,
            rng_seed=rng_seed,
            status="infra_error",
            stop_reason=f"error:ExitCode{proc.returncode}",
            errors=[proc.stderr.strip() or f"exit {proc.returncode}"],
            elapsed_s=elapsed_s,
        )

    try:
        payload = json.loads(proc.stdout)
        if not isinstance(payload, dict):
            raise ValueError("dcverify JSON must be an object")
    except ValueError as exc:
        return _make_error_record(
            arm="devcouncil_dcverify",
            execution_mode="live",
            case=case,
            rep=rep,
            rng_seed=rng_seed,
            status="infra_error",
            stop_reason="error:InvalidJSON",
            errors=[f"dcverify invalid JSON: {exc}"],
            elapsed_s=elapsed_s,
        )

    if payload.get("ok") is False:
        return _make_error_record(
            arm="devcouncil_dcverify",
            execution_mode="live",
            case=case,
            rep=rep,
            rng_seed=rng_seed,
            status="infra_error",
            stop_reason="error:DCVerifyFailed",
            errors=[str(payload.get("error") or "dcverify returned ok=false")],
            elapsed_s=elapsed_s,
        )

    adapted, pre_rejected, pre_reasons = adapt_dcverify_findings(payload)
    scored = score_pr_findings(adapted, case["ground_truth_defects"])
    scored["rejected_findings"] += pre_rejected
    scored["rejection_reasons"] = pre_reasons + list(scored["rejection_reasons"])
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
        "findings_count": len(adapted),
        "provenance": {
            "provider": "devcouncil_dcverify",
            "endpoint_class": "local_binary",
            "resolved_endpoint": "local_binary",
            "models_used": [],
            "attested": False,
            "dcverify_version": (binary_versions or {}).get("dcverify", {}).get("version"),
            "dcverify_commit": (binary_versions or {}).get("dcverify", {}).get("commit"),
        },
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
            "p50": None,
            "p95": None,
            "mean": None,
            "ci_95_low": None,
            "ci_95_high": None,
            "n_repeats": 0,
            "degeneracy_warning": "no repeats: there is no interval",
        }
    mean_val, lo, hi = bootstrap_ci(values, n_boot=n_boot, alpha=0.05, rng_seed=rng_seed, weights=weights)
    p50_val = round(percentile(values, 50.0), 6)
    return {
        "median": p50_val,
        "iqr": round(iqr(values), 6),
        "p50": p50_val,
        "p95": round(percentile(values, 95.0), 6),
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
    """Summarize one arm across repeats, separating infra failures, skipped, and degraded runs from verified denominators."""
    arm_rows = [r for r in records if r.get("arm") == arm]
    usable = usable_rows(arm_rows)
    infra_list = [r for r in arm_rows if is_infra_failure(r) or is_timeout_failure(r)]
    skipped_list = [r for r in arm_rows if is_skipped_run(r) and not is_timeout_failure(r)]
    degraded_list = [
        r
        for r in arm_rows
        if is_degraded_run(r)
        and not is_infra_failure(r)
        and not is_timeout_failure(r)
        and not is_skipped_run(r)
    ]

    degraded_checks_all = sorted(
        {str(chk) for r in degraded_list for chk in (r.get("degraded_checks") or []) if chk}
    )
    shallow_degraded_count = sum(
        1
        for r in degraded_list
        if bool(r.get("shallow_bundle_degraded"))
        or any(str(c) in _SHALLOW_BUNDLE_DEGRADED_CODES for c in (r.get("degraded_checks") or []))
    )
    degraded_summary = {
        "count": len(degraded_list),
        "shallow_bundle_degraded_runs": shallow_degraded_count,
        "checks": degraded_checks_all,
        "cases": [
            {"case_id": r.get("case_id"), "rep": r.get("rep"), "stop_reason": r.get("stop_reason")}
            for r in degraded_list
        ],
    }

    if not usable:
        arm_status = "degraded" if degraded_list else "unverified"
        if degraded_list:
            unverified_reason = (
                "shallow_bundle_degraded"
                if shallow_degraded_count == len(degraded_list)
                else "all_runs_degraded"
            )
        else:
            unverified_reason = "no_usable_runs"
        return {
            "arm": arm,
            "status": arm_status,
            "unverified_reason": unverified_reason,
            "total_records": len(arm_rows),
            "usable_runs": 0,
            "degraded_runs": degraded_summary,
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
    rep_escalation: list[float] = []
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

        fp_rows = [r for r in rows_r if isinstance(r.get("first_pass_escalated"), bool)]
        esc_rate: float | None = None
        miss_rate: float | None = None
        if fp_rows:
            esc_rate = sum(1 for r in fp_rows if r.get("first_pass_escalated")) / len(fp_rows)
            defective_fp_rows = [r for r in fp_rows if (int(r.get("tp", 0)) + int(r.get("fn", 0))) > 0]
            if defective_fp_rows:
                miss_rate = sum(1 for r in defective_fp_rows if r.get("first_pass_missed")) / len(defective_fp_rows)
            else:
                miss_rate = 0.0
            rep_escalation.append(esc_rate)
            rep_miss_rate.append(miss_rate)
            rep_fp_weights.append(float(len(fp_rows)))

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
        if esc_rate is not None:
            rep_entry["first_pass_escalation_rate"] = round(esc_rate, 6)
        if miss_rate is not None:
            rep_entry["first_pass_miss_rate"] = round(miss_rate, 6)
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

    total_accepted = sum(
        int(r["findings_count"])
        if "findings_count" in r and r["findings_count"] is not None
        else int(r.get("tp", 0)) + int(r.get("fp", 0))
        for r in usable
    )
    total_rejected = sum(int(r.get("rejected_findings", 0)) for r in usable)
    total_emitted = total_accepted + total_rejected
    total_tp = sum(int(r.get("tp", 0)) for r in usable)
    total_fn = sum(int(r.get("fn", 0)) for r in usable)

    validity_failures: list[str] = []
    if degraded_list:
        validity_failures.append(
            "shallow_bundle_degraded"
            if shallow_degraded_count == len(degraded_list)
            else "degraded_runs_present"
        )
    if total_emitted > 0 and total_accepted == 0:
        validity_failures.append("all_findings_rejected")
    if (total_tp + total_fn) > 0 and total_tp == 0:
        validity_failures.append("zero_true_positives_on_defective_corpus")

    if degraded_list:
        arm_status = "degraded"
        unverified_reason: str | None = validity_failures[0]
    elif validity_failures:
        arm_status = "unverified"
        unverified_reason = validity_failures[0]
    else:
        arm_status = "verified"
        unverified_reason = None

    summary_out: dict[str, Any] = {
        "arm": arm,
        "status": arm_status,
        "execution_modes": execution_modes,
        "requested_repeats": repeats,
        "completed_repeats": len(by_rep),
        "total_records": len(arm_rows),
        "usable_runs": len(usable),
        "rejected_findings_total": total_rejected,
        "degraded_runs": degraded_summary,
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
            "first_pass_escalation_rate": _summarize_distribution(
                rep_escalation,
                n_boot=n_boot,
                rng_seed=rng_seed + 6,
                weights=rep_fp_weights if rep_escalation else None,
            ),
            "first_pass_miss_rate": _summarize_distribution(
                rep_miss_rate,
                n_boot=n_boot,
                rng_seed=rng_seed + 7,
                weights=rep_fp_weights if rep_miss_rate else None,
            ),
        },
        "per_repeat": per_repeat,
    }
    if unverified_reason is not None:
        summary_out["unverified_reason"] = unverified_reason
        summary_out["validity_failures"] = validity_failures
    arm_prov = _aggregate_arm_provenance(usable)
    if arm_prov is not None:
        summary_out["provenance"] = arm_prov
    return summary_out


def _aggregate_arm_provenance(usable_rows: list[dict[str, Any]]) -> dict[str, Any] | None:
    """Aggregate per-record provenance for a summarized arm."""
    provs = [r["provenance"] for r in usable_rows if isinstance(r.get("provenance"), dict)]
    if not provs:
        return None
    providers = sorted({str(p["provider"]).strip() for p in provs if p.get("provider")})
    ep_classes = sorted({str(p["endpoint_class"]).strip() for p in provs if p.get("endpoint_class")})
    endpoints = sorted({str(p["resolved_endpoint"]).strip() for p in provs if p.get("resolved_endpoint")})
    commits = sorted({str(p["manvi_commit"]).strip() for p in provs if p.get("manvi_commit")})
    versions = sorted({str(p["manvi_version"]).strip() for p in provs if p.get("manvi_version")})
    model_sets = sorted(
        {
            tuple(sorted({str(m).strip() for m in (p.get("models_used") or []) if str(m).strip()}))
            for p in provs
        }
    )
    all_models = sorted({m for ms in model_sets for m in ms})
    attested_count = sum(1 for p in provs if p.get("attested") is True)
    return {
        "provider": providers[0] if len(providers) == 1 else (providers if providers else None),
        "endpoint_class": ep_classes[0] if len(ep_classes) == 1 else (ep_classes if ep_classes else None),
        "resolved_endpoint": endpoints[0] if len(endpoints) == 1 else (endpoints if endpoints else None),
        "models_used": all_models,
        "manvi_version": versions[0] if len(versions) == 1 else (versions if versions else None),
        "manvi_commit": commits[0] if len(commits) == 1 else (commits if commits else None),
        "attested": attested_count == len(provs) and attested_count > 0,
        "attested_records": attested_count,
        "unattested_records": len(provs) - attested_count,
        "mixed_endpoints": len(endpoints) > 1,
        "mixed_models": len(model_sets) > 1,
        "mixed_commits": len(commits) > 1,
    }


def _build_run_provenance(
    args: argparse.Namespace,
    records: list[dict[str, Any]],
    binary_versions: dict[str, dict[str, Any]],
) -> dict[str, Any]:
    """Build top-level run provenance for summary.json from attested records and probed binaries."""
    manvi_arms = {
        "manvi_work_review_pr",
        "manvi_full",
        "manvi_no_devmap",
        "manvi_no_devcouncil",
        "manvi_bare_llm",
        "lappi_pr_plus_manvi_full",
    }
    manvi_rows = [
        r for r in records
        if r.get("arm") in manvi_arms
        and r.get("status") == "ok"
        and isinstance(r.get("provenance"), dict)
    ]

    manvi_prov: dict[str, Any] | None = None
    binaries_out: dict[str, dict[str, Any]] = {}
    for name, info in binary_versions.items():
        binaries_out[name] = {
            "version": info.get("version"),
            "commit": info.get("commit"),
            **({"source": info.get("source")} if info.get("source") else {}),
            **({"socket": info.get("socket")} if "socket" in info else {}),
            **({"backend": info.get("backend")} if "backend" in info else {}),
        }

    if args.mode == "live":
        if manvi_rows:
            agg = _aggregate_arm_provenance(manvi_rows) or {}
            manvi_prov = {
                "provider": agg.get("provider"),
                "endpoint_class": agg.get("endpoint_class"),
                "resolved_endpoint": agg.get("resolved_endpoint"),
                "models_used": agg.get("models_used") or [],
                "manvi_version": agg.get("manvi_version"),
                "manvi_commit": agg.get("manvi_commit"),
                "attested": bool(agg.get("attested")),
                "attested_records": int(agg.get("attested_records", 0)),
                "unattested_records": int(agg.get("unattested_records", 0)),
                "mixed_endpoints": bool(agg.get("mixed_endpoints")),
                "mixed_models": bool(agg.get("mixed_models")),
                "mixed_commits": bool(agg.get("mixed_commits")),
                "configured_provider": args.manvi_provider,
                "configured_endpoint": args.manvi_local_base_url if str(args.manvi_provider).strip().lower() == "local" else None,
                "configured_model": args.manvi_local_model or None,
                "configured_context_window": args.manvi_local_context_window if str(args.manvi_provider).strip().lower() == "local" else None,
            }
            if isinstance(agg.get("manvi_version"), str) or isinstance(agg.get("manvi_commit"), str):
                binaries_out["manvi"] = {
                    "version": agg.get("manvi_version") if isinstance(agg.get("manvi_version"), str) else binaries_out.get("manvi", {}).get("version"),
                    "commit": agg.get("manvi_commit") if isinstance(agg.get("manvi_commit"), str) else binaries_out.get("manvi", {}).get("commit"),
                    "source": "attestation" if agg.get("attested") else "result",
                }
        else:
            probed_manvi = binary_versions.get("manvi") or {}
            is_local = str(args.manvi_provider or "").strip().lower() == "local"
            manvi_prov = {
                "provider": args.manvi_provider,
                "endpoint_class": "loopback" if is_local else None,
                "resolved_endpoint": args.manvi_local_base_url.rstrip("/") if is_local and args.manvi_local_base_url else None,
                "models_used": [args.manvi_local_model] if args.manvi_local_model else [],
                "manvi_version": probed_manvi.get("version"),
                "manvi_commit": probed_manvi.get("commit"),
                "attested": False,
                "attested_records": 0,
                "unattested_records": 0,
                "mixed_endpoints": False,
                "mixed_models": False,
                "mixed_commits": False,
                "configured_provider": args.manvi_provider,
                "configured_endpoint": args.manvi_local_base_url if is_local else None,
                "configured_model": args.manvi_local_model or None,
                "configured_context_window": args.manvi_local_context_window if is_local else None,
            }

    return {
        "provenance_schema_version": 1,
        "execution_mode": args.mode,
        "manvi": manvi_prov,
        "binaries": binaries_out,
    }


_DELTA_METRICS = (
    "precision",
    "recall",
    "fp_per_pr",
    "severity_accuracy",
    "wall_clock_latency_s",
    "cost_usd_per_review",
    "first_pass_escalation_rate",
    "first_pass_miss_rate",
)


def _compute_arm_pair_deltas(
    full_arm: dict[str, Any],
    base_arm: dict[str, Any],
    n_boot: int = 2000,
    rng_seed: int = 0,
) -> dict[str, Any]:
    cur_pr = full_arm.get("per_repeat") or {}
    base_pr = base_arm.get("per_repeat") or {}
    out: dict[str, Any] = {}
    for idx, metric in enumerate(_DELTA_METRICS):
        cur_map = {int(k): float(v[metric]) for k, v in cur_pr.items() if metric in v and v[metric] is not None}
        base_map = {int(k): float(v[metric]) for k, v in base_pr.items() if metric in v and v[metric] is not None}
        if not cur_map or not base_map:
            continue
        deltas, keys = aligned_deltas(cur_map, base_map)
        out[metric] = {
            "paired_repeats": keys,
            **_summarize_distribution(deltas, n_boot=n_boot, rng_seed=rng_seed + idx),
        }
    return out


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
        out[arm] = _compute_arm_pair_deltas(cur, base, n_boot=n_boot, rng_seed=rng_seed)
    return out


ABLATION_PAIRS: tuple[tuple[str, str, str], ...] = (
    ("devmap", "manvi_full", "manvi_no_devmap"),
    ("devcouncil", "manvi_full", "manvi_no_devcouncil"),
    ("lappi_pr", "lappi_pr_plus_manvi_full", "manvi_full"),
    ("full_vs_bare_llm", "manvi_full", "manvi_bare_llm"),
)


def compute_ablation_lifts(
    arm_summaries: dict[str, dict[str, Any]],
    n_boot: int = 2000,
    rng_seed: int = 0,
) -> dict[str, Any]:
    """Compute paired per-repeat integration lift for DevMap, DevCouncil, and Lappi-PR."""
    lifts: dict[str, Any] = {}
    for idx, (label, full_name, base_name) in enumerate(ABLATION_PAIRS):
        full_arm = arm_summaries.get(full_name)
        base_arm = arm_summaries.get(base_name)
        if not full_arm or not base_arm:
            continue
        full_status = str(full_arm.get("status") or "unverified")
        base_status = str(base_arm.get("status") or "unverified")
        if full_status != "verified" or base_status != "verified":
            lifts[label] = {
                "full_arm": full_name,
                "baseline_arm": base_name,
                "status": "unverified",
                "full_arm_status": full_status,
                "baseline_arm_status": base_status,
                "unverified_reason": f"paired_arm_not_verified:{full_name}={full_status},{base_name}={base_status}",
            }
            continue
        pair_deltas = _compute_arm_pair_deltas(full_arm, base_arm, n_boot=n_boot, rng_seed=rng_seed + idx * 16)
        lifts[label] = {
            "full_arm": full_name,
            "baseline_arm": base_name,
            "status": "verified",
            **pair_deltas,
        }
    return lifts


# ===========================================================================
# CLI entry point
# ===========================================================================


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Multi-language PR review defect benchmark harness (n >= 3 repeats)."
    )
    parser.add_argument(
        "--corpus",
        type=Path,
        default=None,
        help="Path to corpus manifest.json (defaults to v3 real-OSS bundle manifest in --mode live, v1 in fixture-replay)",
    )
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
    parser.add_argument("--manvi-bin", type=str, default="manvi", help="Path to manvi binary (live mode)")
    parser.add_argument(
        "--manvi-provider",
        type=str,
        default="local",
        help="MANVI_PR_REVIEW_PROVIDER for live Manvi runs (default: local loopback)",
    )
    parser.add_argument(
        "--manvi-local-base-url",
        type=str,
        default=os.environ.get("MANVI_LLM_LOCAL_BASE_URL", "http://127.0.0.1:8000/v1"),
        help="Loopback OpenAI-compatible base URL written to sandbox_home config.yaml for local Manvi runs",
    )
    parser.add_argument(
        "--manvi-local-model",
        type=str,
        default=os.environ.get("MANVI_LLM_LOCAL_MODEL", ""),
        help="Default local model name written to sandbox_home config.yaml for local Manvi runs",
    )
    parser.add_argument(
        "--manvi-local-context-window",
        type=int,
        default=int(os.environ.get("MANVI_LLM_LOCAL_CONTEXT_WINDOW", "32768")),
        help="Context window passed via MANVI_LLM_LOCAL_CONTEXT_WINDOW for local Manvi runs (default: 32768)",
    )
    parser.add_argument("--devcouncil-bin", type=str, default="devcouncil", help="Path to devcouncil binary (live mode)")
    parser.add_argument("--devmap-bin", type=str, default="", help="Optional path to devmap binary (live mode)")
    parser.add_argument("--dcverify-bin", type=str, default="dcverify", help="Path to dcverify binary (live mode)")
    parser.add_argument(
        "--lappi-socket",
        type=str,
        default=os.environ.get("LAPPI_SOCKET", ""),
        help="Path to external Lappi-PR Unix domain socket (live mode)",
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
    parser.add_argument(
        "--allow-legacy-baseline",
        action="store_true",
        help="Allow --baseline against legacy summaries lacking provenance metadata",
    )
    parser.add_argument(
        "--allow-provenance-mismatch",
        action="store_true",
        help="Allow --baseline despite provider/model/endpoint/attestation provenance mismatch",
    )
    parser.add_argument("--out", type=Path, default=DEFAULT_OUT, help="Output directory for records.json & summary.json")
    return parser.parse_args(argv)


def _dispatch_live_arm(
    *,
    arm: str,
    args: argparse.Namespace,
    case: dict[str, Any],
    worktree_dir: Path,
    diff_text: str,
    rep: int,
    sandbox_home: Path,
    binary_versions: dict[str, dict[str, Any]] | None = None,
) -> dict[str, Any]:
    """Execute one local or ablation arm in live mode with ZERO regex fallback."""
    if arm in ("manvi_work_review_pr", "manvi_full"):
        return _run_live_manvi(
            arm=arm,
            manvi_bin=args.manvi_bin,
            worktree_dir=worktree_dir,
            case=case,
            rep=rep,
            rng_seed=args.seed,
            timeout_s=args.timeout,
            sandbox_home=sandbox_home,
            manvi_provider=args.manvi_provider,
            no_devmap=False,
            no_devcouncil=False,
            manvi_local_base_url=args.manvi_local_base_url,
            manvi_local_model=args.manvi_local_model,
            manvi_local_context_window=args.manvi_local_context_window,
            devmap_bin=args.devmap_bin or None,
            dcverify_bin=args.dcverify_bin if os.path.isfile(args.dcverify_bin) else None,
            devcouncil_bin=args.devcouncil_bin if os.path.isfile(args.devcouncil_bin) else None,
            binary_versions=binary_versions,
        )
    if arm == "manvi_no_devmap":
        return _run_live_manvi(
            arm=arm,
            manvi_bin=args.manvi_bin,
            worktree_dir=worktree_dir,
            case=case,
            rep=rep,
            rng_seed=args.seed,
            timeout_s=args.timeout,
            sandbox_home=sandbox_home,
            manvi_provider=args.manvi_provider,
            no_devmap=True,
            no_devcouncil=False,
            manvi_local_base_url=args.manvi_local_base_url,
            manvi_local_model=args.manvi_local_model,
            manvi_local_context_window=args.manvi_local_context_window,
            devmap_bin=args.devmap_bin or None,
            dcverify_bin=args.dcverify_bin if os.path.isfile(args.dcverify_bin) else None,
            devcouncil_bin=args.devcouncil_bin if os.path.isfile(args.devcouncil_bin) else None,
            binary_versions=binary_versions,
        )
    if arm == "manvi_no_devcouncil":
        return _run_live_manvi(
            arm=arm,
            manvi_bin=args.manvi_bin,
            worktree_dir=worktree_dir,
            case=case,
            rep=rep,
            rng_seed=args.seed,
            timeout_s=args.timeout,
            sandbox_home=sandbox_home,
            manvi_provider=args.manvi_provider,
            no_devmap=False,
            no_devcouncil=True,
            manvi_local_base_url=args.manvi_local_base_url,
            manvi_local_model=args.manvi_local_model,
            manvi_local_context_window=args.manvi_local_context_window,
            devmap_bin=args.devmap_bin or None,
            dcverify_bin=args.dcverify_bin if os.path.isfile(args.dcverify_bin) else None,
            devcouncil_bin=args.devcouncil_bin if os.path.isfile(args.devcouncil_bin) else None,
            binary_versions=binary_versions,
        )
    if arm == "manvi_bare_llm":
        return _run_live_manvi(
            arm=arm,
            manvi_bin=args.manvi_bin,
            worktree_dir=worktree_dir,
            case=case,
            rep=rep,
            rng_seed=args.seed,
            timeout_s=args.timeout,
            sandbox_home=sandbox_home,
            manvi_provider=args.manvi_provider,
            no_devmap=True,
            no_devcouncil=True,
            manvi_local_base_url=args.manvi_local_base_url,
            manvi_local_model=args.manvi_local_model,
            manvi_local_context_window=args.manvi_local_context_window,
            devmap_bin=args.devmap_bin or None,
            dcverify_bin=args.dcverify_bin if os.path.isfile(args.dcverify_bin) else None,
            devcouncil_bin=args.devcouncil_bin if os.path.isfile(args.devcouncil_bin) else None,
            binary_versions=binary_versions,
        )
    if arm == "devcouncil_prgate":
        return _run_live_prgate(
            devcouncil_bin=args.devcouncil_bin,
            worktree_dir=worktree_dir,
            case=case,
            rep=rep,
            rng_seed=args.seed,
            timeout_s=args.timeout,
            sandbox_home=sandbox_home,
            devmap_bin=args.devmap_bin or None,
            dcverify_bin=args.dcverify_bin if os.path.isfile(args.dcverify_bin) else None,
            binary_versions=binary_versions,
        )
    if arm == "devcouncil_dcverify":
        return _run_live_dcverify(
            dcverify_bin=args.dcverify_bin,
            case=case,
            diff_text=diff_text,
            rep=rep,
            rng_seed=args.seed,
            timeout_s=args.timeout,
            worktree_dir=worktree_dir,
            sandbox_home=sandbox_home,
            binary_versions=binary_versions,
        )
    if arm == "lappi_pr_first_pass":
        rec, _ = _run_live_lappi_first_pass(
            arm=arm,
            lappi_socket=args.lappi_socket,
            case=case,
            diff_text=diff_text,
            rep=rep,
            rng_seed=args.seed,
            timeout_s=args.timeout,
        )
        return rec
    if arm == "lappi_pr_plus_manvi_full":
        return _run_live_lappi_plus_manvi(
            lappi_socket=args.lappi_socket,
            manvi_bin=args.manvi_bin,
            worktree_dir=worktree_dir,
            case=case,
            diff_text=diff_text,
            rep=rep,
            rng_seed=args.seed,
            timeout_s=args.timeout,
            sandbox_home=sandbox_home,
            manvi_provider=args.manvi_provider,
            manvi_local_base_url=args.manvi_local_base_url,
            manvi_local_model=args.manvi_local_model,
            manvi_local_context_window=args.manvi_local_context_window,
            devmap_bin=args.devmap_bin or None,
            dcverify_bin=args.dcverify_bin if os.path.isfile(args.dcverify_bin) else None,
            devcouncil_bin=args.devcouncil_bin if os.path.isfile(args.devcouncil_bin) else None,
            binary_versions=binary_versions,
        )
    return _make_error_record(
        arm=arm,
        execution_mode="live",
        case=case,
        rep=rep,
        rng_seed=args.seed,
        status="infra_error",
        stop_reason="error:UnsupportedLiveArm",
        errors=[f"Unsupported live arm: {arm}"],
    )


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    if args.repeats < 3:
        sys.stderr.write(f"error: --repeats must be >= 3 for repeated-run spread and bootstrap CIs (got {args.repeats})\n")
        return 2

    default_corpus = DEFAULT_CORPUS_V3 if args.mode == "live" else DEFAULT_CORPUS
    corpus_path = (args.corpus if args.corpus is not None else default_corpus).resolve()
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

    schema_version = int(manifest.get("schema_version", 1))
    cases = manifest["cases"]
    binary_versions = _collect_binary_versions(args)
    records: list[dict[str, Any]] = []

    for rep in range(args.repeats):
        for case in cases:
            if args.mode == "live":
                # Verify bundle and unpack an ephemeral read-only worktree offline.
                with tempfile.TemporaryDirectory(prefix=f"prbench-{case['id']}-") as td:
                    tmp_root = Path(td)
                    sandbox_home = tmp_root / "home"
                    bundle_error: tuple[str, str] | None = None
                    worktree_dir: Path | None = None
                    diff_text = ""

                    if schema_version in (2, 3):
                        bundle_path = (corpus_dir / case["bundle_path"]).resolve()
                        ok, reason = verify_bundle_sha256(bundle_path, case["bundle_sha256"])
                        if not ok:
                            stop_code = (
                                "error:MissingBundle"
                                if reason == "missing_bundle"
                                else "error:ChecksumMismatch"
                                if reason == "checksum_mismatch"
                                else f"error:{reason}"
                            )
                            bundle_error = (stop_code, f"Bundle verification failed ({reason}): {bundle_path}")
                        else:
                            try:
                                worktree_dir, diff_text = unpack_bundle_worktree(
                                    bundle_path=bundle_path,
                                    base_sha=case["base_sha"],
                                    head_sha=case["head_sha"],
                                    tmp_root=tmp_root,
                                )
                            except RuntimeError as exc:
                                bundle_error = ("error:BundleUnpackFailed", str(exc))
                    else:
                        bundle_error = (
                            "error:MissingBundle",
                            "Live mode requires a v2 or v3 git-bundle corpus (schema_version in (2, 3))",
                        )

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
                        elif bundle_error is not None or worktree_dir is None:
                            stop_code, err_msg = bundle_error or ("error:BundleUnpackFailed", "worktree unavailable")
                            rec = _make_error_record(
                                arm=arm,
                                execution_mode="live",
                                case=case,
                                rep=rep,
                                rng_seed=args.seed,
                                status="infra_error",
                                stop_reason=stop_code,
                                errors=[err_msg],
                            )
                        else:
                            rec = _dispatch_live_arm(
                                arm=arm,
                                args=args,
                                case=case,
                                worktree_dir=worktree_dir,
                                diff_text=diff_text,
                                rep=rep,
                                sandbox_home=sandbox_home,
                                binary_versions=binary_versions,
                            )
                        records.append(rec)
            else:
                if schema_version == 1:
                    diff_text = (corpus_dir / case["diff_fixture"]).read_text(encoding="utf-8")
                else:
                    with tempfile.TemporaryDirectory(prefix=f"prbench-diff-{case['id']}-") as td:
                        _, diff_text = unpack_bundle_worktree(
                            bundle_path=(corpus_dir / case["bundle_path"]).resolve(),
                            base_sha=case["base_sha"],
                            head_sha=case["head_sha"],
                            tmp_root=Path(td),
                        )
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
                    elif arm in ABLATION_ARMS:
                        rec = _make_error_record(
                            arm=arm,
                            execution_mode="fixture_replay",
                            case=case,
                            rep=rep,
                            rng_seed=args.seed,
                            status="skipped",
                            stop_reason="skipped:live_mode_required",
                            errors=[f"Ablation arm {arm!r} requires --mode live"],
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

    ablation_lifts = compute_ablation_lifts(
        arm_summaries,
        n_boot=args.n_boot,
        rng_seed=args.seed,
    )
    run_provenance = _build_run_provenance(args, records, binary_versions)

    summary: dict[str, Any] = {
        "schema_version": schema_version,
        "generated_at": dt.datetime.now(dt.timezone.utc).isoformat(),
        "corpus_version": manifest["corpus_version"],
        "corpus_cases": len(cases),
        "languages": sorted({c["language"] for c in cases}),
        "repeats": args.repeats,
        "seed": args.seed,
        "n_boot": args.n_boot,
        "execution_mode": args.mode,
        "provenance": run_provenance,
        "arms": arm_summaries,
        "ablation_lifts": ablation_lifts,
        "paired_deltas_vs_baseline": {},
    }

    if args.baseline is not None:
        try:
            from benchmarks import compare_pr_review_runs  # type: ignore[import-not-found]
        except ImportError:
            import compare_pr_review_runs  # type: ignore[import-not-found]

        baseline_summary = json.loads(args.baseline.resolve().read_text(encoding="utf-8"))
        comparison = compare_pr_review_runs.compare_summaries(
            baseline_summary,
            summary,
            n_boot=args.n_boot,
            rng_seed=args.seed,
            allow_legacy_baseline=args.allow_legacy_baseline,
            allow_provenance_mismatch=args.allow_provenance_mismatch,
            raise_on_incompatible=False,
        )
        if not comparison["compatible"]:
            sys.stderr.write(compare_pr_review_runs.format_comparison_text(comparison) + "\n")
            return 2
        summary["paired_deltas_vs_baseline"] = comparison["arms"]
        summary["baseline_comparison"] = {
            "compatible": comparison["compatible"],
            "warnings": comparison["warnings"],
            "overrides_applied": comparison["overrides_applied"],
            "binary_version_diffs": comparison["binary_version_diffs"],
        }

    out_dir = args.out.resolve()
    out_dir.mkdir(parents=True, exist_ok=True)
    (out_dir / "records.json").write_text(json.dumps(records, indent=2) + "\n", encoding="utf-8")
    (out_dir / "summary.json").write_text(json.dumps(summary, indent=2) + "\n", encoding="utf-8")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
