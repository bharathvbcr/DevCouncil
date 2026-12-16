#!/usr/bin/env python3
"""Pytest suite for the hermetic multi-language PR review benchmark, fork-replay
orchestrator, committed baseline, and competitor parity matrix.

Covers:
  1. Hermetic 5-language git-bundle corpus (Go, Rust, TypeScript, Swift, Python):
     checksum verification, size bounds, non-fabricated SHAs, and offline
     `git bundle verify` + worktree checkout resolution.
  2. Complete removal of synthetic `_DIFF_RULES` regex fixture replay.
  3. Strict `file:line` citation and evidence snippet enforcement.
  4. Non-pass error/timeout/rate-limit/missing-app/skipped classification.
  5. Repeated-run (`n >= 3`) spread, bootstrap 95% CI, degeneracy warnings,
     paired deltas, and 2x2 DevMap/DevCouncil ablation lift.
  6. Committed live baseline (`benchmarks/results/pr-review-baseline/summary.json`).
  7. End-to-end live CLI execution with 2x2 ablation arms and paired baseline deltas.
  8. End-to-end public-fork replay orchestrator (`fork_replay.py`) against a
     local bare git mirror + local mock GitHub API server, non-public repo
     redaction guardrail, and rate-limit/missing-app/timeout classification.
  9. Dated competitor parity matrix (`docs/parity/pr-review.md`) covering all
     five commercial competitors with dated sources and `unverified` enforcement.
"""
from __future__ import annotations

import http.server
import json
import math
import os
import re
import socketserver
import stat
import subprocess
import sys
import threading
from pathlib import Path
from typing import Any

import pytest

BENCH_DIR = Path(__file__).resolve().parent
REPO_ROOT = BENCH_DIR.parent
CORPUS_DIR = BENCH_DIR / "pr_review_corpus"
MANIFEST_PATH = CORPUS_DIR / "manifest.json"
HARNESS_PATH = BENCH_DIR / "pr_review_bench.py"
FORK_REPLAY_PATH = BENCH_DIR / "fork_replay.py"
BASELINE_SUMMARY_PATH = BENCH_DIR / "results" / "pr-review-baseline" / "summary.json"
PARITY_DOC_PATH = REPO_ROOT / "docs" / "parity" / "pr-review.md"

REQUIRED_LANGUAGES = {"go", "rust", "typescript", "swift", "python"}
REQUIRED_CATEGORIES = {"injected", "historical", "clean_control"}
VALID_SEVERITIES = {"critical", "high", "medium", "low"}
SHA40_RE = re.compile(r"^[0-9a-f]{40}$")
SHA256_RE = re.compile(r"^[0-9a-f]{64}$")
ISO_DATE_RE = re.compile(r"\b20\d{2}-\d{2}-\d{2}\b")

REQUIRED_COMPETITORS = [
    "CodeRabbit",
    "Greptile",
    "Cursor Bugbot",
    "GitHub Copilot code review",
    "Graphite Reviewer",
]


def _import_harness():
    if str(BENCH_DIR) not in sys.path:
        sys.path.insert(0, str(BENCH_DIR))
    import pr_review_bench  # type: ignore[import-not-found]

    return pr_review_bench


def _import_fork_replay():
    if str(BENCH_DIR) not in sys.path:
        sys.path.insert(0, str(BENCH_DIR))
    import fork_replay  # type: ignore[import-not-found]

    return fork_replay


# ---------------------------------------------------------------------------
# 1. Hermetic git-bundle corpus schema, Swift coverage & offline resolution
# ---------------------------------------------------------------------------


def test_corpus_manifest_exists_and_valid_bundle_checksums() -> None:
    assert MANIFEST_PATH.is_file(), f"Missing corpus manifest: {MANIFEST_PATH}"
    manifest = json.loads(MANIFEST_PATH.read_text(encoding="utf-8"))
    assert isinstance(manifest, dict)
    assert manifest.get("schema_version") == 2
    assert set(manifest.get("languages") or []) == REQUIRED_LANGUAGES
    assert "swift" in manifest["languages"]
    assert "java" not in manifest["languages"]

    cases = manifest.get("cases")
    assert isinstance(cases, list) and len(cases) >= 15

    bench = _import_harness()
    assert bench.REQUIRED_LANGUAGES == REQUIRED_LANGUAGES
    errors = bench.validate_corpus_manifest(manifest, corpus_dir=CORPUS_DIR, verify_checksums=True)
    assert errors == [], f"Corpus validation failed: {errors}"


def test_corpus_bundles_resolve_offline_with_real_commits_and_bounds(tmp_path: Path) -> None:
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
        for key in ("base_sha", "head_sha", "upstream_base_sha"):
            sha = case[key]
            assert SHA40_RE.match(sha), f"{cid}: invalid {key}"
            assert not bench.is_fabricated_sha(sha), f"{cid}: fabricated {key}: {sha}"
        assert case["base_sha"] != case["head_sha"]

        assert SHA256_RE.match(case["bundle_sha256"]), f"{cid}: invalid bundle_sha256"
        assert 0 < case["bundle_size_bytes"] <= bench.MAX_BUNDLE_SIZE_BYTES

        wt = tmp_path / cid
        _, diff_text = bench.checkout_bundle_worktree(CORPUS_DIR, case, wt)
        assert diff_text.strip(), f"{cid}: bundle base_sha..head_sha produced empty diff"

        defects = case["ground_truth_defects"]
        if cat == "clean_control":
            assert defects == []
        else:
            assert len(defects) >= 1
            for d in defects:
                assert (wt / d["file"]).is_file(), f"{cid}: defect file {d['file']} missing in unpacked bundle"
                assert d["severity"] in VALID_SEVERITIES
                assert isinstance(d["start_line"], int) and d["start_line"] >= 1
                assert isinstance(d["end_line"], int) and d["end_line"] >= d["start_line"]

    for lang, cats in by_lang.items():
        assert cats == REQUIRED_CATEGORIES, f"Language {lang} missing categories: {REQUIRED_CATEGORIES - cats}"


def test_harness_has_zero_regex_fixture_replay() -> None:
    source = HARNESS_PATH.read_text(encoding="utf-8")
    assert "_DIFF_RULES" not in source, "Hardcoded _DIFF_RULES regex replay must be removed"
    assert "_run_fixture_replay_arm" not in source, "_run_fixture_replay_arm must be removed"
    assert "fixture-replay" not in source, "fixture-replay mode must be removed"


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
# 3. Non-pass error, rate-limit, missing-app & timeout handling
# ---------------------------------------------------------------------------


def test_infra_failures_rate_limits_and_timeouts_never_bias_precision_or_fp_per_pr() -> None:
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
            "status": "rate_limited",
            "stop_reason": "rate_limit:HTTP429",
            "errors": ["HTTP 429 Too Many Requests"],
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
            "case_id": "swift-1",
            "rep": 0,
            "status": "skipped",
            "stop_reason": "skipped:missing_app_installation:test_arm",
            "errors": ["GitHub App not installed"],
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
    assert summary["infra_failures"]["count"] == 3  # rate_limited + infra_error + timeout
    assert summary["skipped_runs"]["count"] == 1  # missing_app_installation
    assert math.isclose(summary["metrics"]["fp_per_pr"]["median"], 1.0, rel_tol=1e-9)
    assert math.isclose(summary["metrics"]["recall"]["median"], 0.0, rel_tol=1e-9)


# ---------------------------------------------------------------------------
# 4. n >= 3 spread, bootstrap CI, degeneracy, aligned deltas & ablation lift
# ---------------------------------------------------------------------------


def test_repeats_below_three_is_rejected_by_cli(tmp_path: Path) -> None:
    proc = subprocess.run(
        [sys.executable, str(HARNESS_PATH), "--mode", "live", "--repeats", "2", "--out", str(tmp_path)],
        capture_output=True,
        text=True,
    )
    assert proc.returncode != 0
    assert "3" in (proc.stderr + proc.stdout)


def test_stats_helpers_bootstrap_ci_iqr_degeneracy_and_aligned_deltas() -> None:
    bench = _import_harness()
    xs = [0.6, 0.8, 1.0]
    mean_val, lo, hi = bench.bootstrap_ci(xs, n_boot=2000, alpha=0.05, rng_seed=42)
    assert math.isclose(mean_val, 0.8, rel_tol=1e-9)
    assert 0.6 <= lo <= mean_val <= hi <= 1.0
    assert bench.ci_degeneracy(xs) is None
    assert math.isclose(bench.iqr(xs), 0.2, rel_tol=1e-9)

    warning = bench.ci_degeneracy([1.0, 1.0, 1.0])
    assert warning is not None and "no observed variance" in warning
    assert math.isclose(bench.weighted_mean([0.5, 1.0], [1.0, 3.0]), 0.875, rel_tol=1e-9)

    deltas, keys = bench.aligned_deltas({0: 0.9, 1: 0.8, 2: 0.85}, {0: 0.7, 2: 0.8, 3: 0.5})
    assert keys == [0, 2]
    assert math.isclose(deltas[0], 0.2, rel_tol=1e-9)
    assert math.isclose(deltas[1], 0.05, rel_tol=1e-9)


# ---------------------------------------------------------------------------
# 5. Committed live baseline verification
# ---------------------------------------------------------------------------


def test_committed_live_baseline_exists_and_has_valid_schema() -> None:
    assert BASELINE_SUMMARY_PATH.is_file(), f"Missing committed baseline: {BASELINE_SUMMARY_PATH}"
    summary = json.loads(BASELINE_SUMMARY_PATH.read_text(encoding="utf-8"))
    assert summary["schema_version"] == 2
    assert summary["execution_mode"] == "live"
    assert summary["repeats"] >= 3
    assert summary["corpus_cases"] >= 15
    assert set(summary["languages"]) == REQUIRED_LANGUAGES
    assert "ablation_lift" in summary

    bench = _import_harness()
    for arm in bench.ALL_ARMS:
        assert arm in summary["arms"], f"Baseline missing arm {arm}"
    assert summary["arms"]["devcouncil_dcverify"]["status"] == "verified"
    assert summary["arms"]["devcouncil_dcverify"]["usable_runs"] >= 45
    assert summary["arms"]["devcouncil_prgate"]["status"] == "verified"


# ---------------------------------------------------------------------------
# 6. Live CLI execution with 2x2 Manvi ablation arms & paired baseline deltas
# ---------------------------------------------------------------------------


def test_cli_live_ablation_arms_and_ablation_lift(tmp_path: Path) -> None:
    """Exercise all four Manvi 2x2 ablation arms live against unpacked git bundles."""
    manifest = json.loads(MANIFEST_PATH.read_text(encoding="utf-8"))
    # Build a small executable mock `manvi` CLI that inspects `--no-devmap` and `--no-devcouncil`
    # and emits valid `serve.PRReviewResult` JSON referencing the real defect on full runs.
    defect_map = {
        c["id"]: c["ground_truth_defects"][0]
        for c in manifest["cases"]
        if c["ground_truth_defects"]
    }
    mock_manvi = tmp_path / "mock-manvi"
    mock_manvi.write_text(
        f"""#!/usr/bin/env python3
import json, sys
args = sys.argv[1:]
no_dm = "--no-devmap" in args
no_dc = "--no-devcouncil" in args
checkout = args[args.index("--checkout") + 1]
base = args[args.index("--base") + 1]
head = args[args.index("--head") + 1]
title = args[args.index("--title") + 1]
defects = {json.dumps(defect_map)}
# Match case by finding which defect file exists in checkout
comments = []
for cid, d in defects.items():
    import os
    if os.path.isfile(os.path.join(checkout, d["file"])):
        # Full arm catches all; ablations omit a deterministic subset to verify lift calculation.
        if not no_dm and not no_dc:
            comments.append({{"path": d["file"], "line": d["start_line"], "severity": d["severity"], "body": d["evidence_rationale"]}})
        elif not no_dc and d["severity"] == "critical":
            comments.append({{"path": d["file"], "line": d["start_line"], "severity": d["severity"], "body": d["evidence_rationale"]}})
        break
print(json.dumps({{
    "ok": True,
    "comments": comments,
    "review_record": {{"findings": []}},
    "budget": {{"input_tokens": 120, "output_tokens": 30, "review_nano_usd": 1500000}},
}}))
""",
        encoding="utf-8",
    )
    mock_manvi.chmod(mock_manvi.stat().st_mode | stat.S_IEXEC)

    out_dir = tmp_path / "live_ablation_out"
    proc = subprocess.run(
        [
            sys.executable,
            str(HARNESS_PATH),
            "--mode",
            "live",
            "--repeats",
            "3",
            "--arms",
            "manvi_full,manvi_no_devmap,manvi_no_devcouncil,manvi_no_devmap_no_devcouncil",
            "--manvi-bin",
            str(mock_manvi),
            "--out",
            str(out_dir),
        ],
        capture_output=True,
        text=True,
    )
    assert proc.returncode == 0, f"CLI failed:\nSTDOUT:\n{proc.stdout}\nSTDERR:\n{proc.stderr}"

    summary = json.loads((out_dir / "summary.json").read_text(encoding="utf-8"))
    assert summary["execution_mode"] == "live"
    assert summary["arms"]["manvi_full"]["status"] == "verified"
    assert summary["arms"]["manvi_full"]["usable_runs"] == 15 * 3
    assert summary["arms"]["manvi_no_devmap"]["status"] == "verified"
    assert summary["ablation_lift"]["devmap_lift"]["status"] == "verified"
    assert summary["ablation_lift"]["combined_lift"]["status"] == "verified"
    # DevMap ablation dropped non-critical findings, so devmap_lift recall delta > 0
    assert summary["ablation_lift"]["devmap_lift"]["metrics"]["recall"]["mean"] > 0.0


# ---------------------------------------------------------------------------
# 7. Automated public-fork competitor replay orchestrator (end-to-end)
# ---------------------------------------------------------------------------


def test_fork_replay_end_to_end_and_guardrails(tmp_path: Path) -> None:
    """Run fork_replay.py against a local bare git mirror and mock GitHub API server."""
    fr = _import_fork_replay()
    bench = _import_harness()
    manifest = json.loads(MANIFEST_PATH.read_text(encoding="utf-8"))
    case = manifest["cases"][0]  # go-injected-nil-deref-01
    defect = case["ground_truth_defects"][0]

    # Create a real local bare git mirror repository
    mirror_bare = tmp_path / "mirror.git"
    subprocess.run(["git", "init", "--bare", "--quiet", str(mirror_bare)], check=True)

    # Start a local mock GitHub REST API server
    state: dict[str, Any] = {
        "pr_seq": 0,
        "prs": {},
        "rate_limit_next": False,
        "missing_app_for": set(),
    }

    class MockGitHubHandler(http.server.BaseHTTPRequestHandler):
        def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
            return

        def _send(self, code: int, payload: Any, headers: dict[str, str] | None = None) -> None:
            raw = json.dumps(payload).encode("utf-8")
            self.send_response(code)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(raw)))
            for k, v in (headers or {}).items():
                self.send_header(k, v)
            self.end_headers()
            self.wfile.write(raw)

        def do_GET(self) -> None:  # noqa: N802
            if state["rate_limit_next"]:
                state["rate_limit_next"] = False
                self._send(429, {"message": "API rate limit exceeded"}, {"X-RateLimit-Remaining": "0"})
                return
            if self.path.endswith("/check-runs"):
                installed = [
                    login
                    for arm_name, logins in fr.COMPETITOR_BOT_LOGINS.items()
                    if arm_name not in state["missing_app_for"]
                    for login in logins[:1]
                ]
                self._send(200, {"installed_apps": installed})
                return
            m = re.match(r"^/repos/[^/]+/[^/]+/pulls/(\d+)/(comments|reviews)$", self.path)
            if m:
                pr_num = int(m.group(1))
                kind = m.group(2)
                pr = state["prs"][pr_num]
                bot = pr["bot_login"]
                if kind == "comments":
                    self._send(
                        200,
                        [
                            {
                                "user": {"login": bot},
                                "path": defect["file"],
                                "line": defect["start_line"],
                                "body": f"High severity nil dereference: {defect['evidence_rationale']}",
                            }
                        ],
                    )
                else:
                    self._send(200, [{"user": {"login": bot}, "state": "COMMENTED"}])
                return
            self._send(404, {"message": "not found"})

        def do_POST(self) -> None:  # noqa: N802
            length = int(self.headers.get("Content-Length", "0"))
            body = json.loads(self.rfile.read(length).decode("utf-8"))
            if state["rate_limit_next"]:
                state["rate_limit_next"] = False
                self._send(429, {"message": "API rate limit exceeded"}, {"X-RateLimit-Remaining": "0"})
                return
            state["pr_seq"] += 1
            num = state["pr_seq"]
            # Determine which bot should reply from PR title `[bench:<arm>:...]`
            m = re.search(r"\[bench:([^:]+):", body.get("title", ""))
            arm_name = m.group(1) if m else "coderabbit"
            bot_login = fr.COMPETITOR_BOT_LOGINS[arm_name][0]
            state["prs"][num] = {"number": num, "bot_login": bot_login, "closed": False}
            self._send(
                201,
                {
                    "number": num,
                    "html_url": f"https://github.com/bench-org/mirror/pull/{num}",
                },
            )

        def do_PATCH(self) -> None:  # noqa: N802
            self._send(200, {"state": "closed"})

    with socketserver.TCPServer(("127.0.0.1", 0), MockGitHubHandler) as httpd:
        port = httpd.server_address[1]
        thread = threading.Thread(target=httpd.serve_forever, daemon=True)
        thread.start()
        try:
            api_base = f"http://127.0.0.1:{port}"
            comp_out = tmp_path / "competitor_results"

            # 1) End-to-end replay across ALL 5 commercial competitors
            proc = subprocess.run(
                [
                    sys.executable,
                    str(FORK_REPLAY_PATH),
                    "--corpus",
                    str(MANIFEST_PATH),
                    "--mirror-repo",
                    "bench-org/mirror",
                    "--mirror-git-url",
                    str(mirror_bare),
                    "--api-base",
                    api_base,
                    "--cases",
                    case["id"],
                    "--repeats",
                    "3",
                    "--poll-timeout",
                    "5",
                    "--poll-interval",
                    "0.05",
                    "--out",
                    str(comp_out),
                ],
                capture_output=True,
                text=True,
            )
            assert proc.returncode == 0, f"fork_replay failed:\n{proc.stderr}"

            # Verify every competitor emitted schema-valid capture with provenance
            for arm in bench.COMPETITOR_ARMS:
                cap_path = comp_out / arm / f"{case['id']}__rep0.json"
                assert cap_path.is_file(), f"Missing capture for {arm}"
                cap = json.loads(cap_path.read_text(encoding="utf-8"))
                assert cap["status"] == "ok"
                assert cap["provenance"]["mirror_repo"] == "bench-org/mirror"
                assert cap["provenance"]["head_sha"] == case["head_sha"]
                assert cap["provenance"]["bot_login"] == fr.COMPETITOR_BOT_LOGINS[arm][0]
                assert len(cap["findings"]) == 1

            # 2) Consume captures directly via `pr_review_bench.py --competitor-results`
            bench_out = tmp_path / "scored_comp"
            proc2 = subprocess.run(
                [
                    sys.executable,
                    str(HARNESS_PATH),
                    "--mode",
                    "live",
                    "--repeats",
                    "3",
                    "--arms",
                    ",".join(bench.COMPETITOR_ARMS),
                    "--competitor-results",
                    str(comp_out),
                    "--out",
                    str(bench_out),
                ],
                capture_output=True,
                text=True,
            )
            assert proc2.returncode == 0, f"pr_review_bench competitor scoring failed:\n{proc2.stderr}"
            comp_summary = json.loads((bench_out / "summary.json").read_text(encoding="utf-8"))
            for arm in bench.COMPETITOR_ARMS:
                assert comp_summary["arms"][arm]["status"] == "verified"
                assert comp_summary["arms"][arm]["usable_runs"] == 3
                assert len(comp_summary["arms"][arm]["provenance"]) >= 1

            # 3) Non-public repository guardrail refuses without dc-redact + consent
            gh = fr.GitHubClient(api_base=api_base, token="")
            private_case = {**case, "is_public_oss": False}
            refused = fr.replay_case_on_mirror(
                arm="coderabbit",
                case=private_case,
                rep=0,
                corpus_dir=CORPUS_DIR,
                mirror_repo="bench-org/mirror",
                mirror_git_url=str(mirror_bare),
                gh=gh,
                poll_timeout_s=2.0,
                poll_interval_s=0.05,
                consent_third_party_redacted=False,
                redact_bin=None,
            )
            assert refused["status"] == "skipped"
            assert refused["stop_reason"] == "skipped:proprietary_redaction_required"

            # 4) Missing GitHub App installation classified as skipped
            state["missing_app_for"].add("graphite_reviewer")
            missing_app = fr.replay_case_on_mirror(
                arm="graphite_reviewer",
                case=case,
                rep=0,
                corpus_dir=CORPUS_DIR,
                mirror_repo="bench-org/mirror",
                mirror_git_url=str(mirror_bare),
                gh=gh,
                poll_timeout_s=2.0,
                poll_interval_s=0.05,
                consent_third_party_redacted=False,
                redact_bin=None,
            )
            assert missing_app["status"] == "skipped"
            assert "missing_app_installation" in missing_app["stop_reason"]
            state["missing_app_for"].clear()

            # 5) Rate-limit (HTTP 429) classified as rate_limited (infra_failure)
            state["rate_limit_next"] = True
            rl = fr.replay_case_on_mirror(
                arm="greptile",
                case=case,
                rep=0,
                corpus_dir=CORPUS_DIR,
                mirror_repo="bench-org/mirror",
                mirror_git_url=str(mirror_bare),
                gh=gh,
                poll_timeout_s=2.0,
                poll_interval_s=0.05,
                consent_third_party_redacted=False,
                redact_bin=None,
            )
            assert rl["status"] == "rate_limited"
            assert bench.is_infra_failure(rl)
        finally:
            httpd.shutdown()


# ---------------------------------------------------------------------------
# 8. Competitor parity matrix enforcement
# ---------------------------------------------------------------------------


def test_parity_doc_exists_covers_all_five_competitors_swift_and_ablations() -> None:
    assert PARITY_DOC_PATH.is_file(), f"Missing parity doc: {PARITY_DOC_PATH}"
    text = PARITY_DOC_PATH.read_text(encoding="utf-8")

    # Must mention Swift and ablation flags/arms
    assert "Swift" in text
    assert "--no-devmap" in text and "--no-devcouncil" in text
    assert "manvi_full" in text and "manvi_no_devmap" in text

    # Must name Manvi, DevCouncil, and all five commercial competitors
    for name in ["Manvi", "DevCouncil", *REQUIRED_COMPETITORS]:
        assert name in text, f"Parity doc missing reviewer: {name}"

    # Dated Sources section must cite documentation for ALL FIVE commercial competitors
    sources_idx = text.find("## Dated Sources")
    assert sources_idx != -1, "Missing '## Dated Sources' section"
    sources_text = text[sources_idx:]
    for comp in ("CodeRabbit", "Greptile", "Cursor Bugbot", "GitHub Copilot", "Graphite Reviewer"):
        assert comp in sources_text, f"Dated Sources missing citation for {comp}"

    # Extract Markdown tables and verify every data cell in the main parity matrix table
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
    assert len(data_rows) >= 7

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
