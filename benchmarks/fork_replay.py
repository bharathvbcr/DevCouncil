#!/usr/bin/env python3
"""Automated public-fork competitor replay orchestrator.

Unpacks checksum-verified shallow git bundles from the PR review corpus,
creates ephemeral base/head branches and pull requests on dedicated public
mirror repositories, polls GitHub review comment APIs with bounded timeouts,
normalizes bot review comments for all five commercial reviewers into
`file:line` findings with `evidence_snippet`, and writes standardized
`competitor_results/<arm>/<case_id>__rep<n>.json` captures consumed by
`benchmarks/pr_review_bench.py --competitor-results`.

Guardrails:
  - Refuses any non-public repository (`is_public_oss != true`) unless BOTH
    `--redact-bin` (`dcredact`) scrubbing AND `--consent-third-party-redacted`
    are explicitly active.
  - Classifies HTTP 429/403 rate limits, missing GitHub App installations,
    and polling timeouts as `infra_error`, `skipped`, or `timeout` so
    incomplete runs never bias precision or FP/PR.
"""
from __future__ import annotations

import argparse
import datetime as dt
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
from pathlib import Path
from typing import Any

HERE = Path(__file__).resolve().parent
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))

import pr_review_bench as bench  # noqa: E402

COMPETITOR_BOT_LOGINS: dict[str, tuple[str, ...]] = {
    "coderabbit": ("coderabbitai[bot]", "coderabbitai"),
    "greptile": ("greptile-apps[bot]", "greptile[bot]", "greptile"),
    "cursor_bugbot": ("cursor[bot]", "cursor-bugbot[bot]", "bugbot[bot]"),
    "github_copilot": ("copilot-pull-request-reviewer[bot]", "github-copilot[bot]", "copilot[bot]"),
    "graphite_reviewer": ("graphite-app[bot]", "graphite-reviewer[bot]", "graphite[bot]"),
}

_SEVERITY_PATTERNS: list[tuple[re.Pattern[str], str]] = [
    (re.compile(r"\b(critical|blocker|p0|sev0|security\s+critical)\b", re.IGNORECASE), "critical"),
    (re.compile(r"\b(high|major|error|p1|sev1|vulnerability|crash|panic|race)\b", re.IGNORECASE), "high"),
    (re.compile(r"\b(medium|warning|moderate|p2|sev2)\b", re.IGNORECASE), "medium"),
    (re.compile(r"\b(low|minor|nit|info|p3|style)\b", re.IGNORECASE), "low"),
]


class GitHubAPIError(RuntimeError):
    def __init__(self, status_code: int, message: str, rate_limited: bool = False):
        super().__init__(message)
        self.status_code = status_code
        self.rate_limited = rate_limited


class GitHubClient:
    """Minimal stdlib-only GitHub REST API client supporting custom `--api-base`."""

    def __init__(self, api_base: str, token: str, timeout_s: float = 30.0):
        self.api_base = api_base.rstrip("/")
        self.token = token
        self.timeout_s = timeout_s

    def _request(self, method: str, path: str, body: dict[str, Any] | None = None) -> Any:
        url = f"{self.api_base}/{path.lstrip('/')}"
        headers = {
            "Accept": "application/vnd.github+json",
            "User-Agent": "devcouncil-fork-replay/1.0",
        }
        if self.token:
            headers["Authorization"] = f"Bearer {self.token}"
        data = None
        if body is not None:
            data = json.dumps(body).encode("utf-8")
            headers["Content-Type"] = "application/json"

        req = urllib.request.Request(url, data=data, headers=headers, method=method)
        try:
            with urllib.request.urlopen(req, timeout=self.timeout_s) as resp:
                raw = resp.read().decode("utf-8")
                return json.loads(raw) if raw.strip() else {}
        except urllib.error.HTTPError as exc:
            err_body = exc.read().decode("utf-8", errors="replace")
            remaining = exc.headers.get("X-RateLimit-Remaining", "") if exc.headers else ""
            rate_limited = exc.code == 429 or (
                exc.code == 403 and (remaining == "0" or "rate limit" in err_body.lower())
            )
            raise GitHubAPIError(exc.code, f"HTTP {exc.code}: {err_body[:300]}", rate_limited=rate_limited) from exc

    def create_pull_request(self, mirror_repo: str, title: str, head: str, base: str, body: str) -> dict[str, Any]:
        return self._request(
            "POST",
            f"/repos/{mirror_repo}/pulls",
            {"title": title, "head": head, "base": base, "body": body},
        )

    def close_pull_request(self, mirror_repo: str, pr_number: int) -> None:
        try:
            self._request("PATCH", f"/repos/{mirror_repo}/pulls/{pr_number}", {"state": "closed"})
        except GitHubAPIError:
            pass

    def list_review_comments(self, mirror_repo: str, pr_number: int) -> list[dict[str, Any]]:
        res = self._request("GET", f"/repos/{mirror_repo}/pulls/{pr_number}/comments")
        return res if isinstance(res, list) else []

    def list_reviews(self, mirror_repo: str, pr_number: int) -> list[dict[str, Any]]:
        res = self._request("GET", f"/repos/{mirror_repo}/pulls/{pr_number}/reviews")
        return res if isinstance(res, list) else []

    def list_installations_or_apps(self, mirror_repo: str) -> list[str]:
        """Optional check-suites / reviews probe; returns installed bot logins if exposed."""
        try:
            res = self._request("GET", f"/repos/{mirror_repo}/check-runs")
            if isinstance(res, dict) and isinstance(res.get("installed_apps"), list):
                return [str(x).lower() for x in res["installed_apps"]]
        except GitHubAPIError as exc:
            if exc.rate_limited:
                raise
        return []


def infer_severity(text: str) -> str:
    for pat, sev in _SEVERITY_PATTERNS:
        if pat.search(text or ""):
            return sev
    return "medium"


def parse_bot_review_comments(arm: str, comments: list[dict[str, Any]]) -> tuple[list[dict[str, Any]], str | None]:
    """Normalize GitHub PR review comments from a commercial bot into benchmark findings."""
    allowed_logins = {login.lower() for login in COMPETITOR_BOT_LOGINS.get(arm, ())}
    findings: list[dict[str, Any]] = []
    matched_login: str | None = None

    for c in comments:
        if not isinstance(c, dict):
            continue
        user = c.get("user") or {}
        login = str(user.get("login") or "").lower()
        if allowed_logins and login not in allowed_logins:
            continue
        matched_login = matched_login or login
        path = c.get("path")
        line = c.get("line") or c.get("original_line") or c.get("start_line")
        end_line = c.get("line") or line
        start_line = c.get("start_line") or line
        body = str(c.get("body") or "").strip()
        if not isinstance(path, str) or not path.strip():
            continue
        if not isinstance(start_line, int) or start_line < 1:
            continue
        if not isinstance(end_line, int) or end_line < start_line:
            end_line = start_line
        snippet = body.splitlines()[0].strip() if body else ""
        findings.append(
            {
                "file": path.strip(),
                "line": start_line,
                "end_line": end_line,
                "citation": f"{path.strip()}:{start_line}" if start_line == end_line else f"{path.strip()}:{start_line}-{end_line}",
                "severity": infer_severity(body),
                "evidence_snippet": snippet[:400],
                "bot_login": login,
            }
        )
    return findings, matched_login


def check_non_public_guardrail(
    case: dict[str, Any],
    consent_third_party_redacted: bool,
    redact_bin: str | None,
) -> tuple[bool, str]:
    """Enforce non-public repository redaction + explicit consent guardrail."""
    if case.get("is_public_oss") is True:
        return True, ""
    if not consent_third_party_redacted:
        return False, "Non-public repo refused: --consent-third-party-redacted is required"
    if not redact_bin or not bench._resolve_binary(redact_bin):
        return False, "Non-public repo refused: dc-redact (--redact-bin) binary is required for scrubbing"
    return True, ""


def _scrub_worktree_with_dcredact(worktree: Path, redact_bin: str, base_sha: str, head_sha: str) -> None:
    """Run dc-redact over changed files before pushing any consented non-public repo."""
    resolved = bench._resolve_binary(redact_bin)
    if not resolved:
        raise RuntimeError(f"dc-redact binary not found: {redact_bin!r}")
    changed = subprocess.run(
        ["git", "-C", str(worktree), "diff", "--name-only", f"{base_sha}..{head_sha}"],
        capture_output=True,
        text=True,
        check=True,
    ).stdout.splitlines()
    for rel in changed:
        fpath = worktree / rel
        if not fpath.is_file():
            continue
        raw = fpath.read_text(encoding="utf-8", errors="replace")
        proc = subprocess.run([resolved], input=raw, capture_output=True, text=True, check=True)
        if proc.stdout != raw:
            fpath.write_text(proc.stdout, encoding="utf-8")


def replay_case_on_mirror(
    *,
    arm: str,
    case: dict[str, Any],
    rep: int,
    corpus_dir: Path,
    mirror_repo: str,
    mirror_git_url: str,
    gh: GitHubClient,
    poll_timeout_s: float,
    poll_interval_s: float,
    consent_third_party_redacted: bool,
    redact_bin: str | None,
    cleanup_branches: bool = True,
) -> dict[str, Any]:
    """Execute one public-fork replay cycle for (arm, case, rep) and return a capture payload."""
    captured_at = dt.datetime.now(dt.timezone.utc).isoformat()
    ok_guard, guard_reason = check_non_public_guardrail(case, consent_third_party_redacted, redact_bin)
    if not ok_guard:
        return {
            "schema_version": 1,
            "arm": arm,
            "case_id": case["id"],
            "rep": rep,
            "status": "skipped",
            "stop_reason": "skipped:proprietary_redaction_required",
            "errors": [guard_reason],
            "wall_clock_latency_s": 0.0,
            "cost_usd": 0.0,
            "tokens_used": 0,
            "findings": [],
            "provenance": {
                "captured_at": captured_at,
                "mirror_repo": mirror_repo,
                "head_sha": case["head_sha"],
            },
        }

    t0 = time.perf_counter()
    run_tag = f"bench-{arm}-{case['id']}-r{rep}-{int(time.time())}"
    base_branch = f"{run_tag}-base"
    head_branch = f"{run_tag}-head"
    pr_number: int | None = None
    pr_url: str | None = None

    try:
        # Check if app installation metadata explicitly indicates the bot is absent.
        installed = gh.list_installations_or_apps(mirror_repo)
        if installed:
            expected = {x.lower() for x in COMPETITOR_BOT_LOGINS.get(arm, ())}
            if not (set(installed) & expected) and arm.lower() not in installed:
                return {
                    "schema_version": 1,
                    "arm": arm,
                    "case_id": case["id"],
                    "rep": rep,
                    "status": "skipped",
                    "stop_reason": f"skipped:missing_app_installation:{arm}",
                    "errors": [f"GitHub App for {arm!r} is not installed on {mirror_repo}"],
                    "wall_clock_latency_s": 0.0,
                    "cost_usd": 0.0,
                    "tokens_used": 0,
                    "findings": [],
                    "provenance": {
                        "captured_at": captured_at,
                        "mirror_repo": mirror_repo,
                        "head_sha": case["head_sha"],
                    },
                }

        with tempfile.TemporaryDirectory(prefix=f"fork-replay-{case['id']}-") as td:
            wt = Path(td) / "wt"
            bench.checkout_bundle_worktree(corpus_dir, case, wt)
            if not case.get("is_public_oss", False) and redact_bin:
                _scrub_worktree_with_dcredact(wt, redact_bin, case["base_sha"], case["head_sha"])

            git_env = {**os.environ, "GIT_TERMINAL_PROMPT": "0"}
            subprocess.run(["git", "-C", str(wt), "remote", "add", "mirror", mirror_git_url], env=git_env, check=True, capture_output=True, text=True)
            subprocess.run(
                [
                    "git",
                    "-C",
                    str(wt),
                    "push",
                    "--quiet",
                    "mirror",
                    f"{case['base_sha']}:refs/heads/{base_branch}",
                    f"{case['head_sha']}:refs/heads/{head_branch}",
                ],
                env=git_env,
                check=True,
                capture_output=True,
                text=True,
            )

            pr = gh.create_pull_request(
                mirror_repo=mirror_repo,
                title=f"[bench:{arm}:r{rep}] {case.get('title', case['id'])}",
                head=head_branch,
                base=base_branch,
                body=f"Automated hermetic corpus replay for `{case['id']}` (rep {rep}).",
            )
            pr_number = int(pr["number"])
            pr_url = str(pr.get("html_url") or f"https://github.com/{mirror_repo}/pull/{pr_number}")

            deadline = time.monotonic() + poll_timeout_s
            allowed_logins = {x.lower() for x in COMPETITOR_BOT_LOGINS.get(arm, ())}
            findings: list[dict[str, Any]] = []
            bot_login: str | None = None
            completed_review = False

            while time.monotonic() <= deadline:
                comments = gh.list_review_comments(mirror_repo, pr_number)
                reviews = gh.list_reviews(mirror_repo, pr_number)
                parsed, matched_login = parse_bot_review_comments(arm, comments)
                bot_reviews = [
                    rv
                    for rv in reviews
                    if str((rv.get("user") or {}).get("login") or "").lower() in allowed_logins
                ]
                if parsed or bot_reviews:
                    findings = parsed
                    bot_login = matched_login or (
                        str((bot_reviews[0].get("user") or {}).get("login") or "").lower() if bot_reviews else None
                    )
                    completed_review = True
                    break
                time.sleep(poll_interval_s)

            elapsed_s = time.perf_counter() - t0
            if cleanup_branches:
                if pr_number is not None:
                    gh.close_pull_request(mirror_repo, pr_number)
                subprocess.run(
                    ["git", "-C", str(wt), "push", "--quiet", "mirror", f":refs/heads/{head_branch}", f":refs/heads/{base_branch}"],
                    env=git_env,
                    check=False,
                    capture_output=True,
                    text=True,
                )

            if not completed_review:
                return {
                    "schema_version": 1,
                    "arm": arm,
                    "case_id": case["id"],
                    "rep": rep,
                    "status": "timeout",
                    "stop_reason": "wall_timeout",
                    "errors": [f"Timed out after {poll_timeout_s}s waiting for {arm} review on PR #{pr_number}"],
                    "wall_clock_latency_s": round(elapsed_s, 6),
                    "cost_usd": 0.0,
                    "tokens_used": 0,
                    "findings": [],
                    "provenance": {
                        "captured_at": captured_at,
                        "mirror_repo": mirror_repo,
                        "pr_number": pr_number,
                        "pr_url": pr_url,
                        "head_sha": case["head_sha"],
                    },
                }

            return {
                "schema_version": 1,
                "arm": arm,
                "case_id": case["id"],
                "rep": rep,
                "status": "ok",
                "stop_reason": "ok",
                "errors": [],
                "wall_clock_latency_s": round(elapsed_s, 6),
                "cost_usd": 0.0,
                "tokens_used": max(1, sum(len(f.get("evidence_snippet", "")) for f in findings) // 4),
                "findings": findings,
                "provenance": {
                    "captured_at": captured_at,
                    "mirror_repo": mirror_repo,
                    "pr_number": pr_number,
                    "pr_url": pr_url,
                    "head_sha": case["head_sha"],
                    "bot_login": bot_login,
                },
            }
    except GitHubAPIError as exc:
        elapsed_s = time.perf_counter() - t0
        if exc.rate_limited:
            return {
                "schema_version": 1,
                "arm": arm,
                "case_id": case["id"],
                "rep": rep,
                "status": "rate_limited",
                "stop_reason": f"rate_limit:HTTP{exc.status_code}",
                "errors": [str(exc)],
                "wall_clock_latency_s": round(elapsed_s, 6),
                "cost_usd": 0.0,
                "tokens_used": 0,
                "findings": [],
                "provenance": {
                    "captured_at": captured_at,
                    "mirror_repo": mirror_repo,
                    "pr_url": pr_url,
                    "head_sha": case["head_sha"],
                },
            }
        return {
            "schema_version": 1,
            "arm": arm,
            "case_id": case["id"],
            "rep": rep,
            "status": "infra_error",
            "stop_reason": f"error:GitHubHTTP{exc.status_code}",
            "errors": [str(exc)],
            "wall_clock_latency_s": round(elapsed_s, 6),
            "cost_usd": 0.0,
            "tokens_used": 0,
            "findings": [],
            "provenance": {
                "captured_at": captured_at,
                "mirror_repo": mirror_repo,
                "pr_url": pr_url,
                "head_sha": case["head_sha"],
            },
        }
    except Exception as exc:  # noqa: BLE001
        elapsed_s = time.perf_counter() - t0
        return {
            "schema_version": 1,
            "arm": arm,
            "case_id": case["id"],
            "rep": rep,
            "status": "infra_error",
            "stop_reason": f"error:{type(exc).__name__}",
            "errors": [str(exc)],
            "wall_clock_latency_s": round(elapsed_s, 6),
            "cost_usd": 0.0,
            "tokens_used": 0,
            "findings": [],
            "provenance": {
                "captured_at": captured_at,
                "mirror_repo": mirror_repo,
                "pr_url": pr_url,
                "head_sha": case["head_sha"],
            },
        }


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Automated public-fork PR replay orchestrator for commercial PR reviewers."
    )
    parser.add_argument("--corpus", type=Path, default=bench.DEFAULT_CORPUS, help="Path to corpus manifest.json")
    parser.add_argument(
        "--arms",
        type=str,
        default=",".join(bench.COMPETITOR_ARMS),
        help="Comma-separated list of competitor arms to replay",
    )
    parser.add_argument("--mirror-repo", type=str, required=True, help="Target public mirror repo (owner/repo)")
    parser.add_argument(
        "--mirror-git-url",
        type=str,
        default="",
        help="Git remote URL for pushing ephemeral branches (defaults to https://github.com/<mirror-repo>.git)",
    )
    parser.add_argument("--api-base", type=str, default="https://api.github.com", help="GitHub REST API base URL")
    parser.add_argument("--token-env", type=str, default="GITHUB_TOKEN", help="Env var holding GitHub API token")
    parser.add_argument("--repeats", type=int, default=1, help="Number of repeats to capture")
    parser.add_argument("--poll-timeout", type=float, default=180.0, help="Per-PR bot review polling timeout in seconds")
    parser.add_argument("--poll-interval", type=float, default=5.0, help="Polling interval in seconds")
    parser.add_argument("--redact-bin", type=str, default="", help="Optional path to dcredact binary for non-public repos")
    parser.add_argument(
        "--consent-third-party-redacted",
        action="store_true",
        help="Explicit approval to scrub and send non-public repos to third-party bots",
    )
    parser.add_argument("--cases", type=str, default="", help="Optional comma-separated subset of case IDs")
    parser.add_argument("--out", type=Path, required=True, help="Output directory for competitor_results captures")
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    corpus_path = args.corpus.resolve()
    corpus_dir = corpus_path.parent
    manifest = json.loads(corpus_path.read_text(encoding="utf-8"))
    errors = bench.validate_corpus_manifest(manifest, corpus_dir=corpus_dir, verify_checksums=True)
    if errors:
        sys.stderr.write("error: corpus manifest validation failed:\n")
        for err in errors:
            sys.stderr.write(f"  - {err}\n")
        return 1

    requested_arms = [a.strip() for a in args.arms.split(",") if a.strip()]
    unknown = [a for a in requested_arms if a not in bench.COMPETITOR_ARMS]
    if unknown:
        sys.stderr.write(f"error: unknown competitor arm(s): {', '.join(unknown)}\n")
        return 2

    token = os.environ.get(args.token_env, "").strip()
    mirror_git_url = args.mirror_git_url.strip() or f"https://github.com/{args.mirror_repo}.git"
    gh = GitHubClient(api_base=args.api_base, token=token)

    cases = manifest["cases"]
    if args.cases.strip():
        wanted = {c.strip() for c in args.cases.split(",") if c.strip()}
        cases = [c for c in cases if c["id"] in wanted]

    out_dir = args.out.resolve()
    for arm in requested_arms:
        arm_dir = out_dir / arm
        arm_dir.mkdir(parents=True, exist_ok=True)
        for rep in range(args.repeats):
            for case in cases:
                capture = replay_case_on_mirror(
                    arm=arm,
                    case=case,
                    rep=rep,
                    corpus_dir=corpus_dir,
                    mirror_repo=args.mirror_repo,
                    mirror_git_url=mirror_git_url,
                    gh=gh,
                    poll_timeout_s=args.poll_timeout,
                    poll_interval_s=args.poll_interval,
                    consent_third_party_redacted=args.consent_third_party_redacted,
                    redact_bin=args.redact_bin or None,
                )
                target = arm_dir / f"{case['id']}__rep{rep}.json"
                target.write_text(json.dumps(capture, indent=2) + "\n", encoding="utf-8")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
