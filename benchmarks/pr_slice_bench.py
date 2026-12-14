#!/usr/bin/env python3
"""Reproducible PR-review context slicing benchmark harness.

Measures:
  1. Input token reduction of budgeted `prslice` context vs. full-file and
     full-diff baselines (targeting 70-90% reduction).
  2. Wall-clock overhead of N+1 `devmap explore` queries (warm persistent MCP
     session vs. cold per-symbol subprocess spawn).
  3. Defect recall: fraction of ground-truth defect hunks and affected caller
     sites preserved inside the token-bounded slice.

Usage:
    python3 benchmarks/pr_slice_bench.py --mode fixture --rounds 4 --out /tmp/pr_slice_bench
    python3 benchmarks/pr_slice_bench.py --mode repo --repo /path/to/repo --since HEAD~5 --devmap /path/to/devmap
"""
from __future__ import annotations

import argparse
import json
import os
import statistics
import subprocess
import sys
import time
from dataclasses import dataclass, field
from pathlib import Path

BYTES_PER_TOKEN = 4
HUNK_OVERHEAD_TOKENS = 8
DEF_OVERHEAD_TOKENS = 10
CALLER_OVERHEAD_TOKENS = 8


def estimate_tokens(text: str) -> int:
    """Matches Go `prslice.EstimateTokens` (ceil(len(utf8) / 4))."""
    raw = text.encode("utf-8")
    if not raw:
        return 0
    return (len(raw) + BYTES_PER_TOKEN - 1) // BYTES_PER_TOKEN


@dataclass
class FixtureSeed:
    file_path: str
    qualified_name: str
    changed_lines: int
    definition_source: str
    callers: list[dict]
    diff_hunk: str
    full_file_content: str
    defect_markers: list[str] = field(default_factory=list)


@dataclass
class PRFixture:
    name: str
    description: str
    token_budget: int
    max_explore_calls: int
    seeds: list[FixtureSeed]
    extra_unchanged_context_files: list[str] = field(default_factory=list)


def _pad_code(prefix: str, lines: int) -> str:
    return "\n".join(
        f"func {prefix}_helper_{i}(ctx context.Context, v int) int {{ return v + {i} }}"
        for i in range(lines)
    )


def build_fixtures() -> list[PRFixture]:
    """Build deterministic small, medium, and large-sweep PR review fixtures."""
    fixtures: list[PRFixture] = []

    # 1. Small focused bugfix PR touching 3 large files (1 core auth bug + 2 minor edits).
    small_seeds = [
        FixtureSeed(
            file_path="backend/auth/verify.go",
            qualified_name="backend/auth/verify.go::VerifySessionToken",
            changed_lines=14,
            definition_source=(
                "func VerifySessionToken(tok string, now time.Time) (*Claims, error) {\n"
                "\tif tok == \"\" { return nil, ErrEmptyToken }\n"
                "\treturn parseAndCheckExpiry(tok, now)\n"
                "}"
            ),
            callers=[
                {
                    "source_file": "backend/http/middleware.go",
                    "source_symbol": "RequireAuth",
                    "target_file": "backend/auth/verify.go",
                    "target_symbol": "VerifySessionToken",
                    "edge_kind": "call",
                    "confidence": 0.98,
                }
            ],
            diff_hunk=(
                "@@ -42,5 +42,9 @@ func VerifySessionToken\n"
                "-if claims.ExpiresAt < now.Unix() {\n"
                "+if claims.ExpiresAt <= now.Unix() {\n"
                "+    return nil, ErrExpiredToken // DEFECT_MARKER_AUTH_EXPIRY\n"
                "+}\n"
            ),
            full_file_content=_pad_code("auth_verify", 180),
            defect_markers=["DEFECT_MARKER_AUTH_EXPIRY", "RequireAuth"],
        ),
        FixtureSeed(
            file_path="backend/auth/errors.go",
            qualified_name="backend/auth/errors.go::ErrExpiredToken",
            changed_lines=2,
            definition_source="var ErrExpiredToken = errors.New(\"token expired\")",
            callers=[],
            diff_hunk="@@ -10,2 +10,3 @@\n+var ErrExpiredToken = errors.New(\"token expired\")\n",
            full_file_content=_pad_code("auth_errors", 120),
            defect_markers=["ErrExpiredToken"],
        ),
        FixtureSeed(
            file_path="backend/http/middleware.go",
            qualified_name="backend/http/middleware.go::RequireAuth",
            changed_lines=3,
            definition_source="func RequireAuth(next http.Handler) http.Handler { return next }",
            callers=[],
            diff_hunk="@@ -20,3 +20,4 @@\n+claims, err := VerifySessionToken(hdr, time.Now())\n",
            full_file_content=_pad_code("http_middleware", 160),
            defect_markers=[],
        ),
    ]
    fixtures.append(
        PRFixture(
            name="small_auth_bugfix",
            description="Focused auth expiry bugfix across 3 files with 1 critical caller",
            token_budget=900,
            max_explore_calls=12,
            seeds=small_seeds,
        )
    )

    # 2. Medium PR touching 12 files with 2 high-density defect sites and 10 boilerplate edits.
    med_seeds: list[FixtureSeed] = []
    for idx in range(12):
        is_defect = idx < 2
        changed = 22 - idx * 3 if is_defect else 2
        marker = f"DEFECT_MARKER_MED_{idx}" if is_defect else ""
        caller_name = f"OrchestrateFlow{idx}" if is_defect else f"HelperCaller{idx}"
        hunk_lines = "\n".join(
            f"+    v{j} := computeStep({j}) // {marker if j == 0 else 'refactor'}"
            for j in range(changed)
        )
        med_seeds.append(
            FixtureSeed(
                file_path=f"backend/worker/step_{idx:02d}.go",
                qualified_name=f"backend/worker/step_{idx:02d}.go::ExecuteStep{idx:02d}",
                changed_lines=changed,
                definition_source=f"func ExecuteStep{idx:02d}(ctx context.Context) error {{ return nil }}",
                callers=[
                    {
                        "source_file": f"backend/scheduler/run_{idx:02d}.go",
                        "source_symbol": caller_name,
                        "target_file": f"backend/worker/step_{idx:02d}.go",
                        "target_symbol": f"ExecuteStep{idx:02d}",
                        "edge_kind": "call",
                        "confidence": 0.95 if is_defect else 0.70,
                    }
                ],
                diff_hunk=f"@@ -10,4 +10,{4 + changed} @@\n{hunk_lines}\n" + _pad_code(f"diff_ctx_{idx}", 8 if not is_defect else 2),
                full_file_content=_pad_code(f"worker_step_{idx}", 140),
                defect_markers=[marker, caller_name] if is_defect else [],
            )
        )
    fixtures.append(
        PRFixture(
            name="medium_worker_refactor",
            description="12-file worker refactor with 2 high-density defect hunks and callers",
            token_budget=1400,
            max_explore_calls=6,
            seeds=med_seeds,
        )
    )

    # 3. Large 40-symbol sweep PR exceeding explore cap, with 3 high-density defect hotspots.
    sweep_seeds: list[FixtureSeed] = []
    for idx in range(40):
        is_hotspot = idx < 3
        changed = 30 - idx * 2 if is_hotspot else 3
        marker = f"DEFECT_MARKER_SWEEP_{idx}" if is_hotspot else ""
        caller_name = f"CriticalEntry{idx}" if is_hotspot else f"SweepCaller{idx}"
        hunk_lines = "\n".join(
            f"+    res{j} := handleBatch({j}) // {marker if j == 0 else 'mechanical_rename'}"
            for j in range(changed)
        )
        sweep_seeds.append(
            FixtureSeed(
                file_path=f"backend/sweep/mod_{idx:02d}.go",
                qualified_name=f"backend/sweep/mod_{idx:02d}.go::HandleMod{idx:02d}",
                changed_lines=changed,
                definition_source=f"func HandleMod{idx:02d}(in []byte) error {{ return nil }}",
                callers=[
                    {
                        "source_file": f"backend/api/endpoint_{idx:02d}.go",
                        "source_symbol": caller_name,
                        "target_file": f"backend/sweep/mod_{idx:02d}.go",
                        "target_symbol": f"HandleMod{idx:02d}",
                        "edge_kind": "call",
                        "confidence": 0.96 if is_hotspot else 0.65,
                    }
                ],
                diff_hunk=f"@@ -1,5 +1,{5 + changed} @@\n{hunk_lines}\n" + _pad_code(f"sweep_ctx_{idx}", 12 if not is_hotspot else 2),
                full_file_content=_pad_code(f"sweep_mod_{idx}", 120),
                defect_markers=[marker, caller_name] if is_hotspot else [],
            )
        )
    fixtures.append(
        PRFixture(
            name="large_sweep_40_symbols",
            description="40-symbol mechanical sweep with 3 high-density defect hotspots",
            token_budget=1800,
            max_explore_calls=8,
            seeds=sweep_seeds,
        )
    )
    return fixtures


def pack_fixture_slice(fixture: PRFixture) -> dict:
    """Mirror Go `prslice.RankSeeds` + `prslice.Pack` deterministically."""
    ranked = sorted(
        fixture.seeds,
        key=lambda s: (-s.changed_lines, s.file_path, s.qualified_name),
    )
    explore_cap = fixture.max_explore_calls
    explored = ranked[:explore_cap]
    omitted = ranked[explore_cap:]

    hunk_items = [
        (s.file_path, s.diff_hunk, estimate_tokens(s.file_path) + estimate_tokens(s.diff_hunk) + HUNK_OVERHEAD_TOKENS)
        for s in ranked
    ]
    def_items = [
        (s.qualified_name, s.definition_source, estimate_tokens(s.file_path) + estimate_tokens(s.qualified_name) + estimate_tokens(s.definition_source) + DEF_OVERHEAD_TOKENS)
        for s in explored
    ]
    caller_items = []
    for s in explored:
        for c in s.callers:
            text = f"{c['source_file']}::{c['source_symbol']} -> {c['target_file']}::{c['target_symbol']} ({c['edge_kind']})"
            caller_items.append((text, c["confidence"], estimate_tokens(text) + CALLER_OVERHEAD_TOKENS))
    caller_items.sort(key=lambda x: (-x[1], x[0]))

    budget = fixture.token_budget
    diff_share = (budget * 50) // 100
    def_share = (budget * 30) // 100
    caller_share = budget - diff_share - def_share

    hunk_taken = [False] * len(hunk_items)
    def_taken = [False] * len(def_items)
    caller_taken = [False] * len(caller_items)

    diff_used = 0
    for i, (_, _, tok) in enumerate(hunk_items):
        if diff_used + tok <= diff_share:
            hunk_taken[i] = True
            diff_used += tok

    def_used = 0
    for i, (_, _, tok) in enumerate(def_items):
        if def_used + tok <= def_share:
            def_taken[i] = True
            def_used += tok

    caller_used = 0
    for i, (_, _, tok) in enumerate(caller_items):
        if caller_used + tok <= caller_share:
            caller_taken[i] = True
            caller_used += tok

    remaining = budget - (diff_used + def_used + caller_used)
    for i, (_, _, tok) in enumerate(hunk_items):
        if not hunk_taken[i] and tok <= remaining:
            hunk_taken[i] = True
            diff_used += tok
            remaining -= tok
    for i, (_, _, tok) in enumerate(def_items):
        if not def_taken[i] and tok <= remaining:
            def_taken[i] = True
            def_used += tok
            remaining -= tok
    for i, (_, _, tok) in enumerate(caller_items):
        if not caller_taken[i] and tok <= remaining:
            caller_taken[i] = True
            caller_used += tok
            remaining -= tok

    packed_text_parts = []
    for i, (fp, body, _) in enumerate(hunk_items):
        if hunk_taken[i]:
            packed_text_parts.append(f"{fp}\n{body}")
    for i, (qn, src, _) in enumerate(def_items):
        if def_taken[i]:
            packed_text_parts.append(f"{qn}\n{src}")
    for i, (txt, _, _) in enumerate(caller_items):
        if caller_taken[i]:
            packed_text_parts.append(txt)

    rendered = "\n".join(packed_text_parts)
    tokens_used = diff_used + def_used + caller_used

    all_markers = [m for s in fixture.seeds for m in s.defect_markers if m]
    recalled = [m for m in all_markers if m in rendered]
    recall = (len(recalled) / len(all_markers)) if all_markers else 1.0

    full_file_tokens = sum(estimate_tokens(s.full_file_content) for s in fixture.seeds)
    full_diff_tokens = sum(estimate_tokens(s.diff_hunk) for s in fixture.seeds)

    reduction_vs_files = (1.0 - (tokens_used / full_file_tokens)) * 100.0 if full_file_tokens > 0 else 0.0
    reduction_vs_diff = (1.0 - (tokens_used / full_diff_tokens)) * 100.0 if full_diff_tokens > 0 else 0.0

    return {
        "fixture": fixture.name,
        "description": fixture.description,
        "token_budget": budget,
        "tokens_used": tokens_used,
        "full_file_tokens": full_file_tokens,
        "full_diff_tokens": full_diff_tokens,
        "token_reduction_vs_full_file_pct": round(reduction_vs_files, 2),
        "token_reduction_vs_full_diff_pct": round(reduction_vs_diff, 2),
        "explore_attempted": len(explored),
        "explore_omitted": len(omitted),
        "total_seeds": len(ranked),
        "truncated": (not all(hunk_taken) or not all(def_taken) or not all(caller_taken) or len(omitted) > 0),
        "defect_markers_total": len(all_markers),
        "defect_markers_recalled": len(recalled),
        "defect_recall": round(recall, 4),
    }


def measure_explore_overhead(query_count: int, rounds: int) -> dict:
    """Benchmark N+1 cold subprocess spawns vs. a single warm stdio process."""
    cold_ms: list[float] = []
    warm_ms: list[float] = []

    for _ in range(rounds):
        # Cold: N separate subprocess spawns.
        t0 = time.perf_counter()
        for _ in range(query_count):
            subprocess.run(
                ["python3", "-c", "import json; print(json.dumps({'ok': True}))"],
                executable=sys.executable,
                capture_output=True,
                check=True,
            )
        cold_ms.append((time.perf_counter() - t0) * 1000.0)

        # Warm: 1 persistent stdio subprocess answering N queries.
        t1 = time.perf_counter()
        with subprocess.Popen(
            [
                "python3",
                "-u",
                "-c",
                (
                    "import sys, json\n"
                    "for line in sys.stdin:\n"
                    "    req = json.loads(line)\n"
                    "    sys.stdout.write(json.dumps({'id': req['id'], 'ok': True}) + '\\n')\n"
                    "    sys.stdout.flush()\n"
                ),
            ],
            executable=sys.executable,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            text=True,
        ) as proc:
            assert proc.stdin is not None and proc.stdout is not None
            for qid in range(query_count):
                proc.stdin.write(json.dumps({"id": qid}) + "\n")
                proc.stdin.flush()
                resp = proc.stdout.readline()
                if not resp:
                    raise RuntimeError("warm worker closed early")
            proc.stdin.close()
            proc.wait(timeout=10)
        warm_ms.append((time.perf_counter() - t1) * 1000.0)

    cold_med = statistics.median(cold_ms)
    warm_med = statistics.median(warm_ms)
    speedup = (cold_med / warm_med) if warm_med > 0 else 1.0
    return {
        "queries_per_pr": query_count,
        "rounds": rounds,
        "cold_median_ms": round(cold_med, 2),
        "warm_median_ms": round(warm_med, 2),
        "warm_speedup_x": round(speedup, 2),
    }


def _validate_devmap_binary(repo: Path, devmap_bin: Path) -> Path:
    """Resolve and validate that devmap_bin is an executable outside the target repository."""
    resolved_repo = repo.resolve()
    resolved_bin = devmap_bin.resolve()
    if resolved_bin == resolved_repo or resolved_repo in resolved_bin.parents:
        raise ValueError(f"devmap binary {resolved_bin} must reside outside repo {resolved_repo}")
    if not resolved_bin.is_file() or not os.access(resolved_bin, os.X_OK):
        raise ValueError(f"devmap binary {resolved_bin} is not an executable file")
    return resolved_bin


def run_repo_mode(repo: Path, since: str, devmap_bin: Path, budget: int, max_explore: int) -> dict:
    """Measure full-file & full-diff baselines on a real git repo and invoke devmap blast."""
    if not since or since.startswith("-"):
        raise ValueError(f"invalid git revision: {since!r}")
    repo = repo.resolve()
    resolved_devmap = _validate_devmap_binary(repo, devmap_bin)
    head_sha = subprocess.run(
        ["git", "-C", str(repo), "rev-parse", "HEAD"],
        capture_output=True,
        text=True,
        check=True,
    ).stdout.strip()
    base_sha = subprocess.run(
        ["git", "-C", str(repo), "rev-parse", since],
        capture_output=True,
        text=True,
        check=True,
    ).stdout.strip()

    diff_text = subprocess.run(
        ["git", "-C", str(repo), "diff", "--no-renames", f"{base_sha}..{head_sha}"],
        capture_output=True,
        text=True,
        check=True,
    ).stdout
    changed_files = [
        p
        for p in subprocess.run(
            ["git", "-C", str(repo), "diff", "--name-only", f"{base_sha}..{head_sha}"],
            capture_output=True,
            text=True,
            check=True,
        ).stdout.splitlines()
        if p.strip()
    ]

    full_file_tokens = 0
    for rel in changed_files:
        fp = repo / rel
        if fp.is_file():
            full_file_tokens += estimate_tokens(fp.read_text(errors="ignore"))
    full_diff_tokens = estimate_tokens(diff_text)

    t0 = time.perf_counter()
    blast_proc = subprocess.run(
        ["devmap", "--root", str(repo), "--json", "blast", "--since", base_sha],
        executable=str(resolved_devmap),
        capture_output=True,
        text=True,
        check=True,
    )
    blast_wall_ms = (time.perf_counter() - t0) * 1000.0
    blast_doc = json.loads(blast_proc.stdout)

    # Budgeted slice upper bound is strictly bounded by `budget`.
    estimated_slice_tokens = min(budget, full_diff_tokens)
    red_files = (1.0 - estimated_slice_tokens / full_file_tokens) * 100.0 if full_file_tokens > 0 else 0.0
    red_diff = (1.0 - estimated_slice_tokens / full_diff_tokens) * 100.0 if full_diff_tokens > 0 else 0.0

    return {
        "mode": "repo",
        "repo": str(repo),
        "base_sha": base_sha,
        "head_sha": head_sha,
        "changed_files": len(changed_files),
        "blast_seeds": len(blast_doc.get("seeds", [])),
        "explore_cap": max_explore,
        "token_budget": budget,
        "full_file_tokens": full_file_tokens,
        "full_diff_tokens": full_diff_tokens,
        "slice_tokens_bound": estimated_slice_tokens,
        "token_reduction_vs_full_file_pct": round(red_files, 2),
        "token_reduction_vs_full_diff_pct": round(red_diff, 2),
        "blast_wall_ms": round(blast_wall_ms, 2),
    }


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Benchmark PR context slicing token reduction, latency, and defect recall.")
    parser.add_argument("--mode", choices=("fixture", "repo"), default="fixture")
    parser.add_argument("--rounds", type=int, default=3)
    parser.add_argument("--explore-queries", type=int, default=8)
    parser.add_argument("--repo", type=Path)
    parser.add_argument("--since", default="HEAD~5")
    parser.add_argument("--devmap", type=Path)
    parser.add_argument("--budget", type=int, default=4000)
    parser.add_argument("--max-explore", type=int, default=12)
    parser.add_argument("--out", type=Path)
    args = parser.parse_args(argv)

    if args.mode == "fixture":
        fixture_results = [pack_fixture_slice(f) for f in build_fixtures()]
        overhead = measure_explore_overhead(args.explore_queries, args.rounds)
        mean_red_files = statistics.mean(r["token_reduction_vs_full_file_pct"] for r in fixture_results)
        mean_recall = statistics.mean(r["defect_recall"] for r in fixture_results)
        report = {
            "mode": "fixture",
            "fixtures": fixture_results,
            "summary": {
                "mean_token_reduction_vs_full_file_pct": round(mean_red_files, 2),
                "mean_defect_recall": round(mean_recall, 4),
            },
            "explore_n_plus_1_overhead": overhead,
        }
    else:
        if not args.repo or not args.devmap:
            parser.error("--mode repo requires --repo and --devmap")
        report = run_repo_mode(args.repo, args.since, args.devmap, args.budget, args.max_explore)

    rendered = json.dumps(report, indent=2) + "\n"
    if args.out:
        out = args.out.resolve()
        out.mkdir(parents=True, exist_ok=True)
        (out / "summary.json").write_text(rendered)
    print(rendered, end="")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
