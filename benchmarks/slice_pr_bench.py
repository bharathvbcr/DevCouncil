#!/usr/bin/env python3
"""Reproducible PR-review token, latency, and defect-recall benchmark for `devmap slice-pr`.

Compares `devmap slice-pr --since <base> --budget <tokens> --json` against two
PR-review context baselines on frozen repository commit ranges:

  1. `full_file`: full contents of every changed file at the PR head commit.
  2. `full_diff`: full unified diff (`git diff <base> <head>`).

Outputs machine-readable `records.json` and `summary.json` containing token
reduction ratios, latency percentiles (min/p50/p95/max), and defect-recall
parity against full-diff baselines.

Example:
    python3 benchmarks/slice_pr_bench.py \
        --devmap rust/target/debug/devmap \
        --repo . \
        --since HEAD~5 \
        --budget 8000 \
        --rounds 5 \
        --out /tmp/slice-pr-bench
"""
from __future__ import annotations

import argparse
import hashlib
import json
import math
import os
import re
import shutil
import subprocess
import time
from pathlib import Path
from typing import Any

BYTES_PER_TOKEN = 4
_UNSAFE_SLUG_RE = re.compile(r"[^A-Za-z0-9_-]+")


def validate_devmap_binary(path: Path) -> Path:
    resolved = path.resolve()
    if not resolved.is_file() or not os.access(resolved, os.X_OK):
        raise SystemExit(f"--devmap must point to an executable file: {resolved}")
    return resolved


def safe_case_slug(name: str) -> str:
    cleaned = _UNSAFE_SLUG_RE.sub("_", name).strip("_") or "case"
    cleaned = cleaned[:48]
    if cleaned != name:
        suffix = hashlib.sha256(name.encode("utf-8")).hexdigest()[:8]
        return f"{cleaned}-{suffix}"
    return cleaned


def safe_scratch_path(scratch: Path, *parts: str) -> Path:
    scratch_root = scratch.resolve()
    candidate = (scratch_root.joinpath(*parts)).resolve()
    if not candidate.is_relative_to(scratch_root) or candidate == scratch_root:
        raise ValueError(f"benchmark path escapes scratch directory: {candidate}")
    return candidate


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for block in iter(lambda: handle.read(1 << 20), b""):
            digest.update(block)
    return digest.hexdigest()


def estimate_tokens(byte_count: int) -> int:
    if byte_count <= 0:
        return 0
    return (byte_count + BYTES_PER_TOKEN - 1) // BYTES_PER_TOKEN


def percentile(values: list[float], pct: float) -> float:
    if not values:
        return 0.0
    ordered = sorted(values)
    if len(ordered) == 1:
        return ordered[0]
    rank = (pct / 100.0) * (len(ordered) - 1)
    lo = math.floor(rank)
    hi = math.ceil(rank)
    if lo == hi:
        return ordered[lo]
    frac = rank - lo
    return ordered[lo] + frac * (ordered[hi] - ordered[lo])


def latency_summary(samples_s: list[float]) -> dict[str, Any]:
    ms = [s * 1000.0 for s in samples_s]
    return {
        "n": len(samples_s),
        "min_ms": round(min(ms), 3) if ms else 0.0,
        "p50_ms": round(percentile(ms, 50.0), 3),
        "p95_ms": round(percentile(ms, 95.0), 3),
        "max_ms": round(max(ms), 3) if ms else 0.0,
    }


def reduction_ratio(slice_tokens: int, baseline_tokens: int) -> float | None:
    if baseline_tokens <= 0:
        return None
    return round(1.0 - (slice_tokens / baseline_tokens), 6)


def run_git(repo: Path, *args: str) -> bytes:
    proc = subprocess.run(
        ["git", "-C", str(repo), *args],
        capture_output=True,
        check=True,
        env={**os.environ, "GIT_CONFIG_GLOBAL": "/dev/null"},
    )
    return proc.stdout


def baseline_full_diff(repo: Path, base_sha: str, head_sha: str) -> tuple[str, int]:
    diff_bytes = run_git(repo, "diff", "--no-color", base_sha, head_sha)
    return diff_bytes.decode("utf-8", errors="replace"), estimate_tokens(len(diff_bytes))


def baseline_full_files(repo: Path, base_sha: str, head_sha: str) -> tuple[list[str], int]:
    raw = run_git(repo, "diff", "--name-only", "-z", base_sha, head_sha)
    paths = [p.decode("utf-8", errors="replace") for p in raw.split(b"\x00") if p]
    total_bytes = 0
    for rel in paths:
        proc = subprocess.run(
            ["git", "-C", str(repo), "cat-file", "-s", f"{head_sha}:{rel}"],
            check=False,
            capture_output=True,
            text=True,
            env={**os.environ, "GIT_CONFIG_GLOBAL": "/dev/null"},
        )
        if proc.returncode == 0:
            try:
                total_bytes += int(proc.stdout.strip())
            except ValueError:
                pass
    return paths, estimate_tokens(total_bytes)


def slice_text_corpus(report: dict[str, Any]) -> str:
    parts: list[str] = []
    for h in report.get("hunks", []):
        parts.append(h.get("file_path", ""))
        parts.append(h.get("patch", ""))
    for s in report.get("symbols", []):
        parts.append(s.get("qualified_name", ""))
        parts.append(s.get("body", ""))
    for c in report.get("callers", []):
        parts.append(c.get("qualified_name", ""))
        parts.append(c.get("body", ""))
    for c in report.get("callees", []):
        parts.append(c.get("qualified_name", ""))
        parts.append(c.get("body", ""))
    return "\n".join(parts)


def evaluate_defect_recall(
    report: dict[str, Any],
    full_diff_text: str,
    changed_paths: list[str],
    defect_markers: list[str] | None,
) -> dict[str, Any]:
    corpus = slice_text_corpus(report)
    if defect_markers:
        markers = defect_markers
        mode = "explicit_defect_markers"
    else:
        markers = sorted(set(changed_paths))
        mode = "changed_file_coverage"
    if not markers:
        return {
            "mode": mode,
            "total_markers": 0,
            "slice_matched": 0,
            "full_diff_matched": 0,
            "slice_recall": 1.0,
            "full_diff_recall": 1.0,
            "parity_ratio": 1.0,
        }
    slice_hits = sum(1 for m in markers if m in corpus)
    diff_hits = sum(1 for m in markers if m in full_diff_text)
    slice_recall = slice_hits / len(markers)
    diff_recall = diff_hits / len(markers)
    parity = 1.0 if diff_recall == 0 else min(1.0, slice_recall / diff_recall)
    return {
        "mode": mode,
        "total_markers": len(markers),
        "slice_matched": slice_hits,
        "full_diff_matched": diff_hits,
        "slice_recall": round(slice_recall, 6),
        "full_diff_recall": round(diff_recall, 6),
        "parity_ratio": round(parity, 6),
    }


def load_cases(args: argparse.Namespace, repo: Path) -> list[dict[str, Any]]:
    cases: list[dict[str, Any]] = []
    if args.cases:
        raw = json.loads(args.cases.read_text())
        for idx, entry in enumerate(raw):
            cases.append({
                "name": entry.get("name", f"case-{idx}"),
                "base": entry["base"],
                "head": entry["head"],
                "defect_markers": entry.get("defect_markers"),
            })
    elif args.commits:
        for idx, spec in enumerate(args.commits):
            if ".." not in spec:
                raise SystemExit(f"--commits entry {spec!r} must be in <base>..<head> format")
            base, head = spec.split("..", 1)
            cases.append({"name": f"range-{idx}", "base": base, "head": head, "defect_markers": None})
    else:
        cases.append({"name": "default", "base": args.since, "head": "HEAD", "defect_markers": None})

    resolved: list[dict[str, Any]] = []
    for case in cases:
        base_sha = run_git(repo, "rev-parse", case["base"]).decode().strip()
        head_sha = run_git(repo, "rev-parse", case["head"]).decode().strip()
        resolved.append({**case, "base_sha": base_sha, "head_sha": head_sha})
    return resolved


def benchmark_case(
    devmap_bin: Path,
    repo: Path,
    scratch: Path,
    case: dict[str, Any],
    budget: int,
    depth: int,
    max_hunks: int,
    rounds: int,
) -> dict[str, Any]:
    base_sha = case["base_sha"]
    head_sha = case["head_sha"]
    repo_head = run_git(repo, "rev-parse", "HEAD").decode().strip()
    slug = safe_case_slug(str(case["name"]))

    worktree_dir: Path | None = None
    worktree_added = False
    target_repo = repo
    db_path = safe_scratch_path(scratch, f"store-{slug}-{head_sha[:8]}", "devmap.sqlite")
    env = {**os.environ, "GIT_CONFIG_GLOBAL": "/dev/null"}

    try:
        db_path.parent.mkdir(parents=True, exist_ok=True)
        if head_sha != repo_head:
            worktree_dir = safe_scratch_path(scratch, f"wt-{slug}-{head_sha[:8]}")
            subprocess.run(
                ["git", "-C", str(repo), "worktree", "add", "--detach", "--quiet", str(worktree_dir), head_sha],
                check=True,
                capture_output=True,
            )
            worktree_added = True
            target_repo = worktree_dir

        build_proc = subprocess.run(
            ["devmap", "--db", str(db_path), "--progress", "never", "build", "--full", str(target_repo)],
            check=False,
            executable=str(devmap_bin),
            capture_output=True,
            env=env,
        )
        if build_proc.returncode != 0:
            raise SystemExit(
                f"case {case['name']}: devmap build failed: {build_proc.stderr.decode(errors='replace')[-2000:]}"
            )

        diff_text, full_diff_tokens = baseline_full_diff(target_repo, base_sha, head_sha)
        changed_paths, full_file_tokens = baseline_full_files(target_repo, base_sha, head_sha)

        samples_s: list[float] = []
        last_report: dict[str, Any] = {}
        for r in range(rounds):
            t0 = time.perf_counter()
            proc = subprocess.run(
                [
                    "devmap",
                    "--db", str(db_path),
                    "--root", str(target_repo),
                    "--json",
                    "--progress", "never",
                    "slice-pr",
                    "--since", base_sha,
                    "--budget", str(budget),
                    "--depth", str(depth),
                    "--max-hunks", str(max_hunks),
                ],
                executable=str(devmap_bin),
                check=False,
                capture_output=True,
                env=env,
            )
            wall_s = time.perf_counter() - t0
            if proc.returncode != 0:
                raise SystemExit(
                    f"case {case['name']} round {r}: slice-pr failed: {proc.stderr.decode(errors='replace')[-2000:]}"
                )
            report = json.loads(proc.stdout)
            if report["tokens_used"] > budget:
                raise SystemExit(f"case {case['name']}: tokens_used {report['tokens_used']} > budget {budget}")
            if report["shown"] + report["hidden"] != report["total"]:
                raise SystemExit(
                    f"case {case['name']}: shown({report['shown']}) + hidden({report['hidden']}) != total({report['total']})"
                )
            samples_s.append(wall_s)
            last_report = report

        slice_tokens = int(last_report["tokens_used"])
        recall = evaluate_defect_recall(last_report, diff_text, changed_paths, case.get("defect_markers"))

        return {
            "name": case["name"],
            "base_sha": base_sha,
            "head_sha": head_sha,
            "changed_files": len(changed_paths),
            "budget": budget,
            "full_file_tokens": full_file_tokens,
            "full_diff_tokens": full_diff_tokens,
            "slice_pr_tokens": slice_tokens,
            "reduction_vs_full_file": reduction_ratio(slice_tokens, full_file_tokens),
            "reduction_vs_full_diff": reduction_ratio(slice_tokens, full_diff_tokens),
            "completeness": {
                "shown": last_report["shown"],
                "hidden": last_report["hidden"],
                "total": last_report["total"],
                "truncated": last_report["truncated"],
                "complete": last_report["complete"],
                "unattributed": len(last_report["unattributed"]),
                "unavailable": [u["kind"] for u in last_report["unavailable"]],
            },
            "defect_recall": recall,
            "latency": latency_summary(samples_s),
            "samples_s": [round(s, 6) for s in samples_s],
        }
    finally:
        if worktree_added and worktree_dir is not None:
            subprocess.run(
                ["git", "-C", str(repo), "worktree", "remove", "--force", str(worktree_dir)],
                check=False,
                capture_output=True,
            )


def _parity_summary(values: list[float]) -> dict[str, Any] | None:
    if not values:
        return None
    return {
        "cases": len(values),
        "min": round(min(values), 6),
        "p50": round(percentile(values, 50.0), 6),
        "mean": round(sum(values) / len(values), 6),
    }


def aggregate_summary(
    devmap_bin: Path,
    repo: Path,
    budget: int,
    depth: int,
    max_hunks: int,
    rounds: int,
    records: list[dict[str, Any]],
) -> dict[str, Any]:
    all_samples = [s for rec in records for s in rec["samples_s"]]
    tot_full_file = sum(r["full_file_tokens"] for r in records)
    tot_full_diff = sum(r["full_diff_tokens"] for r in records)
    tot_slice = sum(r["slice_pr_tokens"] for r in records)
    explicit_recalls = [
        r["defect_recall"]["parity_ratio"]
        for r in records
        if r["defect_recall"]["mode"] == "explicit_defect_markers"
    ]
    coverage_parities = [
        r["defect_recall"]["parity_ratio"]
        for r in records
        if r["defect_recall"]["mode"] == "changed_file_coverage"
    ]
    return {
        "devmap": {"path": str(devmap_bin), "sha256": sha256_file(devmap_bin)},
        "repo": str(repo),
        "budget": budget,
        "depth": depth,
        "max_hunks": max_hunks,
        "rounds": rounds,
        "cases": len(records),
        "totals": {
            "full_file_tokens": tot_full_file,
            "full_diff_tokens": tot_full_diff,
            "slice_pr_tokens": tot_slice,
            "reduction_vs_full_file": reduction_ratio(tot_slice, tot_full_file),
            "reduction_vs_full_diff": reduction_ratio(tot_slice, tot_full_diff),
        },
        "defect_recall_parity": _parity_summary(explicit_recalls),
        "changed_file_coverage_parity": _parity_summary(coverage_parities),
        "latency": latency_summary(all_samples),
    }


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--devmap", type=Path, required=True, help="Path to devmap binary")
    parser.add_argument("--repo", type=Path, required=True, help="Path to git repository")
    parser.add_argument("--since", default="HEAD~5", help="Base revision when --commits/--cases are not given")
    parser.add_argument("--commits", action="append", help="Commit range <base>..<head> (repeatable)")
    parser.add_argument("--cases", type=Path, help="JSON file of frozen PR cases [{name, base, head, defect_markers}]")
    parser.add_argument("--budget", type=int, default=8000)
    parser.add_argument("--depth", type=int, default=3)
    parser.add_argument("--max-hunks", type=int, default=64)
    parser.add_argument("--rounds", type=int, default=5)
    parser.add_argument("--out", type=Path, required=True, help="Output directory (must not exist)")
    args = parser.parse_args()

    devmap_bin = validate_devmap_binary(args.devmap)
    repo = args.repo.resolve()
    out = args.out.resolve()
    out.mkdir(parents=True, exist_ok=False)
    scratch = out / "scratch"
    scratch.mkdir(parents=True, exist_ok=True)

    try:
        cases = load_cases(args, repo)
        records = [
            benchmark_case(
                devmap_bin=devmap_bin,
                repo=repo,
                scratch=scratch,
                case=case,
                budget=args.budget,
                depth=args.depth,
                max_hunks=args.max_hunks,
                rounds=args.rounds,
            )
            for case in cases
        ]
        summary = aggregate_summary(
            devmap_bin=devmap_bin,
            repo=repo,
            budget=args.budget,
            depth=args.depth,
            max_hunks=args.max_hunks,
            rounds=args.rounds,
            records=records,
        )
        (out / "records.json").write_text(json.dumps(records, indent=2) + "\n")
        (out / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")
        print(json.dumps(summary, indent=2))
        return 0
    finally:
        shutil.rmtree(scratch, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())
