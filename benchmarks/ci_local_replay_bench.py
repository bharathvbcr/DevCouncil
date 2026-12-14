#!/usr/bin/env python3
"""Git-replay and fault-injection calibration benchmark for `devmap affected` + `CI:local`.

Covers:
  - `DevCouncil/rust/devmap-cli/src/commands/affected.rs` (`devmap --json affected`)
  - `GitPulse/src-tauri/src/ci_local.rs` (`plan_ci_from_affected` and `rust_scope`)

Measures across >= 100 verified test-breaking mutations/commits in public Rust,
TypeScript/TSX, and Go repositories (all inside isolated temporary git worktrees):
  1. Defect-escape rate (scoped CI:local passes when the full test suite fails).
  2. Fail-closed fallback rate and breakdown by exact planner reason
     (`rust_scope_mixed_integration_and_unit`, `rust_scope_multiple_unit_files`,
     `rust_scope_non_filter_stem`, `no_tests_reached`, `fail_closed_graph`, etc.).
  3. Repeated wall-time trials (1 warmup + N measured runs, median/IQR/stdev/noise floor)
     comparing scoped CI:local against full test suites, `vitest --changed`, and
     `cargo nextest`.

Writes machine-readable JSON (`summary.json`) and Markdown (`REPORT.md`) under
`DevCouncil/benchmarks/results/ci-local-replay/`.
"""

from __future__ import annotations

import argparse
import dataclasses
import datetime as dt
import json
import os
import platform
import re
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any, Dict, List, Optional, Tuple


REPO_ROOT = Path(__file__).resolve().parents[1]
DEFAULT_OUT_DIR = REPO_ROOT / "benchmarks" / "results" / "ci-local-replay"

ESCAPE_GATE_MAX_RATE = 0.05     # <= 5% escaped test failures
FALLBACK_GATE_MAX_RATE = 0.30   # <= 30% fallback to full suite
SAVINGS_GATE_MIN_RATE = 0.20    # >= 20% wall-time savings
MIN_BREAKING_CASES = 100

NON_FILTER_STEMS = {"mod", "lib", "main"}


def find_devmap_bin() -> str:
    env_bin = os.environ.get("DEVMAP_BIN")
    if env_bin and Path(env_bin).is_file() and os.access(env_bin, os.X_OK):
        return env_bin
    for cand in (
        REPO_ROOT / "rust" / "target" / "release" / "devmap",
        REPO_ROOT / "rust" / "target" / "debug" / "devmap",
    ):
        if cand.is_file() and os.access(cand, os.X_OK):
            return str(cand)
    found = shutil.which("devmap")
    if found:
        return found
    raise RuntimeError("devmap binary not found")


def find_nextest_bin() -> Optional[str]:
    for cand in ("/tmp/cargo-nextest", shutil.which("cargo-nextest")):
        if cand and Path(cand).is_file() and os.access(cand, os.X_OK):
            return cand
    return None


def run_cmd(
    cmd: List[str],
    cwd: Path,
    env: Optional[Dict[str, str]] = None,
    timeout: int = 180,
) -> subprocess.CompletedProcess[str]:
    merged = os.environ.copy()
    if env:
        merged.update(env)
    proc = subprocess.Popen(
        cmd,
        cwd=str(cwd),
        env=merged,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        start_new_session=True,
    )
    try:
        stdout, stderr = proc.communicate(timeout=timeout)
    except subprocess.TimeoutExpired:
        try:
            os.killpg(proc.pid, 9)
        except ProcessLookupError:
            pass
        proc.wait()
        raise
    return subprocess.CompletedProcess(cmd, proc.returncode, stdout, stderr)


def git_head_sha(repo_path: Path) -> str:
    p = run_cmd(["git", "rev-parse", "HEAD"], cwd=repo_path, timeout=15)
    if p.returncode != 0:
        raise RuntimeError(f"git rev-parse HEAD failed: {p.stderr}")
    return p.stdout.strip()


# ---------------------------------------------------------------------------
# Exact 1:1 port of GitPulse/src-tauri/src/ci_local.rs:L870-L1263 planner logic
# ---------------------------------------------------------------------------

def test_runner_family(path: str) -> Optional[str]:
    norm = path.replace("\\", "/")
    if norm.endswith(".rs"):
        return "rust"
    if norm.endswith(".go"):
        return "go"
    if norm.endswith(".py"):
        return "python"
    if any(
        norm.endswith(ext)
        for ext in (".ts", ".tsx", ".js", ".jsx", ".mjs", ".cjs", ".mts", ".cts", ".svelte")
    ):
        return "frontend"
    return None


def rust_integration_test_name(path: str) -> Optional[str]:
    norm = path.replace("\\", "/")
    if "/" not in norm:
        return None
    parent, file_name = norm.rsplit("/", 1)
    if not file_name.endswith(".rs"):
        return None
    if parent == "tests" or parent.endswith("/tests"):
        return file_name[: -len(".rs")]
    return None


def rust_unit_filter(path: str) -> Tuple[Optional[str], Optional[str]]:
    norm = path.replace("\\", "/")
    parent, file_name = norm.rsplit("/", 1) if "/" in norm else ("", norm)
    dirs = parent.split("/") if parent else []
    in_src = "src" in dirs and not any(d in ("tests", "benches", "examples") for d in dirs)
    if not in_src:
        return None, "rust_scope_non_src_unit_file"
    stem = file_name[:-3] if file_name.endswith(".rs") else file_name
    stem = stem.replace("-", "_")
    is_ident = bool(stem) and not stem[0].isdigit() and all(c.isalnum() or c == "_" for c in stem)
    if not is_ident or stem in NON_FILTER_STEMS:
        return None, "rust_scope_non_filter_stem"
    return stem, None


def rust_scope(paths: List[str]) -> Tuple[Optional[Tuple[str, Any]], Optional[str]]:
    integration: List[str] = []
    unit: List[str] = []
    for p in paths:
        iname = rust_integration_test_name(p)
        if iname is not None:
            integration.append(iname)
        else:
            unit.append(p)
    integration = sorted(set(integration))
    unit = sorted(set(unit))

    if integration and unit:
        return None, "rust_scope_mixed_integration_and_unit"
    if len(unit) > 1:
        return None, "rust_scope_multiple_unit_files"
    if unit:
        stem, err = rust_unit_filter(unit[0])
        if err:
            return None, err
        return ("unit_filter", stem), None
    return ("integration", integration), None


def plan_ci_from_affected(
    seeds: List[str],
    affected_payload: Dict[str, Any],
    available_families: set[str],
) -> Dict[str, Any]:
    """Mirror `plan_ci_from_affected` in `GitPulse/src-tauri/src/ci_local.rs`."""
    if not seeds:
        return {"scoped": False, "fallback_reason": "no_seeds", "test_files": [], "commands": []}

    tests_block = affected_payload.get("tests") or {}
    res = tests_block.get("resolution")
    unavailable = isinstance(res, dict) and "Unavailable" in res
    walk_incomplete = tests_block.get("walk_incomplete") is not None
    truncated = bool(tests_block.get("truncated", False))
    if unavailable or walk_incomplete or truncated:
        return {
            "scoped": False,
            "fallback_reason": "fail_closed_graph",
            "test_files": [],
            "commands": [],
        }

    test_files = [
        item["path"].replace("\\", "/")
        for item in (tests_block.get("items") or [])
        if isinstance(item, dict) and item.get("path")
    ]
    if not test_files:
        return {
            "scoped": False,
            "fallback_reason": "no_tests_reached",
            "test_files": [],
            "commands": [],
        }

    by_family: Dict[str, List[str]] = {}
    uncovered: List[str] = []
    for p in test_files:
        fam = test_runner_family(p)
        if fam is None:
            uncovered.append(p)
        else:
            by_family.setdefault(fam, []).append(p)

    if uncovered:
        return {
            "scoped": False,
            "fallback_reason": "uncovered_runner",
            "test_files": test_files,
            "commands": [],
        }

    r_scope = None
    if "rust" in by_family:
        r_scope, r_err = rust_scope(by_family["rust"])
        if r_err:
            return {
                "scoped": False,
                "fallback_reason": r_err,
                "test_files": test_files,
                "commands": [],
            }

    for fam in by_family:
        if fam not in available_families:
            return {
                "scoped": False,
                "fallback_reason": "missing_ci_runner",
                "test_files": test_files,
                "commands": [],
            }

    commands: List[Tuple[str, List[str]]] = []
    if "frontend" in by_family:
        commands.append(("frontend", ["npx", "vitest", "run", *sorted(set(by_family["frontend"]))]))
    if "rust" in by_family and r_scope is not None:
        kind, val = r_scope
        if kind == "integration":
            args = ["cargo", "test"]
            for name in val:
                args.extend(["--test", name])
            commands.append(("rust", args))
        else:
            commands.append(("rust", ["cargo", "test", "--lib", "--", val]))
    if "go" in by_family:
        pkgs = sorted(
            set(
                "./" + p.rsplit("/", 1)[0] if "/" in p.lstrip("./") else "."
                for p in by_family["go"]
            )
        )
        commands.append(("go", ["go", "test", "-count=1", *pkgs]))

    return {
        "scoped": True,
        "fallback_reason": None,
        "test_files": test_files,
        "commands": commands,
    }


# ---------------------------------------------------------------------------
# Deterministic fault-injection mutation generator
# ---------------------------------------------------------------------------

MUTATION_RULES: List[Tuple[str, str, str]] = [
    ("eq_to_ne", " == ", " != "),
    ("ne_to_eq", " != ", " == "),
    ("gte_to_lt", " >= ", " < "),
    ("lte_to_gt", " <= ", " > "),
    ("gt_to_lte", " > ", " <= "),
    ("lt_to_gte", " < ", " >= "),
    ("plus_one_to_two", " + 1", " + 2"),
    ("minus_one_to_two", " - 1", " - 2"),
    ("true_to_false", "return true", "return false"),
    ("false_to_true", "return false", "return true"),
]


def is_production_source(rel_path: str, language: str) -> bool:
    norm = rel_path.replace("\\", "/")
    if language == "rust":
        return norm.startswith("src/") and norm.endswith(".rs")
    if language == "go":
        return norm.endswith(".go") and not norm.endswith("_test.go") and "/_codegen/" not in f"/{norm}"
    if language == "frontend":
        return (
            norm.startswith("src/")
            and (norm.endswith(".ts") or norm.endswith(".tsx"))
            and ".test." not in norm
            and ".spec." not in norm
        )
    return False


def find_candidate_mutations(wt_root: Path, language: str, limit: int = 160) -> List[Dict[str, Any]]:
    """Scan production source files for deterministic single-line mutations."""
    candidates: List[Dict[str, Any]] = []
    # List tracked files via git ls-files
    p = run_cmd(["git", "ls-files"], cwd=wt_root, timeout=15)
    files = [f for f in p.stdout.splitlines() if is_production_source(f, language)]
    files.sort()

    for rel in files:
        abs_p = wt_root / rel
        if not abs_p.is_file():
            continue
        lines = abs_p.read_text(encoding="utf-8", errors="ignore").splitlines(keepends=True)
        in_cfg_test = False
        per_file_count = 0
        for idx, line in enumerate(lines):
            stripped = line.strip()
            if language == "rust" and "#[cfg(test)]" in stripped:
                in_cfg_test = True
            if in_cfg_test:
                break
            if stripped.startswith(("//", "/*", "*", "#", "import ", "use ", "package ")):
                continue
            for rule_name, old, new in MUTATION_RULES:
                if old in line:
                    mutated_line = line.replace(old, new, 1)
                    if mutated_line != line:
                        candidates.append(
                            {
                                "file": rel,
                                "line_no": idx + 1,
                                "rule": rule_name,
                                "orig_line": line,
                                "mutated_line": mutated_line,
                            }
                        )
                        per_file_count += 1
                        break
            if per_file_count >= 14:
                break
        if len(candidates) >= limit:
            break
    return candidates


def apply_mutation(wt_root: Path, mut: Dict[str, Any]) -> None:
    p = wt_root / mut["file"]
    lines = p.read_text(encoding="utf-8").splitlines(keepends=True)
    lines[mut["line_no"] - 1] = mut["mutated_line"]
    p.write_text("".join(lines), encoding="utf-8")


def restore_file(wt_root: Path, rel_path: str) -> None:
    run_cmd(["git", "checkout", "--", rel_path], cwd=wt_root, timeout=30)


@dataclasses.dataclass
class ReplayRepo:
    name: str
    repo_url: str
    local_path: Path
    language: str  # "rust" | "go" | "frontend"
    full_test_cmd: List[str]
    target_cases: int
    cargo_target_dir: Optional[Path] = None


def replay_repo(repo: ReplayRepo, devmap_bin: str) -> Dict[str, Any]:
    commit = git_head_sha(repo.local_path)
    print(f"[replay] {repo.name} @ {commit[:12]} ({repo.language}, target={repo.target_cases})...", flush=True)

    with tempfile.TemporaryDirectory(prefix=f"devmap-replay-{repo.name}-") as tmp:
        tmp_path = Path(tmp)
        wt_root = tmp_path / "wt"
        db_path = tmp_path / "devmap.sqlite"

        wt_add = run_cmd(
            ["git", "worktree", "add", "--detach", str(wt_root), commit],
            cwd=repo.local_path,
            timeout=60,
        )
        if wt_add.returncode != 0:
            raise RuntimeError(f"git worktree add failed for {repo.name}: {wt_add.stderr}")

        try:
            if repo.language == "frontend":
                src_nm = repo.local_path / "node_modules"
                if src_nm.is_dir() and not (wt_root / "node_modules").exists():
                    os.symlink(src_nm, wt_root / "node_modules")

            env: Dict[str, str] = {}
            if repo.cargo_target_dir:
                env["CARGO_TARGET_DIR"] = str(repo.cargo_target_dir)
                env["CARGO_INCREMENTAL"] = "0"

            # Build devmap index once on clean HEAD
            b = run_cmd([devmap_bin, "--db", str(db_path), "--root", str(wt_root), "build", "."], cwd=wt_root, timeout=180)
            if b.returncode != 0:
                raise RuntimeError(f"devmap build failed on {repo.name}: {b.stderr}")

            # Verify baseline full suite passes
            base = run_cmd(repo.full_test_cmd, cwd=wt_root, env=env, timeout=180)
            if base.returncode != 0:
                raise RuntimeError(f"Baseline full test suite failed on {repo.name}: {base.stderr[-400:]}")

            candidates = find_candidate_mutations(wt_root, repo.language, limit=repo.target_cases * 6)
            # Cache `devmap affected <file>` per file since the clean-HEAD graph determines affected tests for the edited file
            affected_cache: Dict[str, Dict[str, Any]] = {}

            cases: List[Dict[str, Any]] = []
            for mut in candidates:
                if len(cases) >= repo.target_cases:
                    break

                rel_file = mut["file"]
                apply_mutation(wt_root, mut)
                try:
                    # 1. Confirm this mutation actually breaks the full test suite
                    test_timeout = 45 if repo.language == "frontend" else 25
                    try:
                        full_p = run_cmd(repo.full_test_cmd, cwd=wt_root, env=env, timeout=test_timeout)
                    except subprocess.TimeoutExpired:
                        continue  # Mutation caused infinite loop / hang; skip
                    if full_p.returncode == 0:
                        continue  # Not a test-breaking mutation; skip

                    # 2. Query `devmap --json affected <rel_file>`
                    if rel_file not in affected_cache:
                        aff_p = run_cmd(
                            [devmap_bin, "--db", str(db_path), "--root", str(wt_root), "--json", "affected", rel_file],
                            cwd=wt_root,
                            timeout=60,
                        )
                        if aff_p.returncode == 0:
                            affected_cache[rel_file] = json.loads(aff_p.stdout)
                        else:
                            affected_cache[rel_file] = {"tests": {"resolution": {"Unavailable": {"reason": aff_p.stderr.strip()}}}}

                    aff_payload = affected_cache[rel_file]
                    plan = plan_ci_from_affected([rel_file], aff_payload, {repo.language})

                    if plan["scoped"]:
                        # Execute scoped command(s)
                        scoped_failed = False
                        for _fam, cmd in plan["commands"]:
                            try:
                                sp = run_cmd(cmd, cwd=wt_root, env=env, timeout=test_timeout)
                                if sp.returncode != 0:
                                    scoped_failed = True
                                    break
                            except subprocess.TimeoutExpired:
                                scoped_failed = True
                                break
                        escaped = not scoped_failed
                        cases.append(
                            {
                                "file": rel_file,
                                "line": mut["line_no"],
                                "rule": mut["rule"],
                                "scoped": True,
                                "fallback_reason": None,
                                "affected_test_count": len(plan["test_files"]),
                                "caught": scoped_failed,
                                "escaped": escaped,
                            }
                        )
                    else:
                        # Fail-closed fallback runs the full suite, which already caught the defect
                        cases.append(
                            {
                                "file": rel_file,
                                "line": mut["line_no"],
                                "rule": mut["rule"],
                                "scoped": False,
                                "fallback_reason": plan["fallback_reason"],
                                "affected_test_count": len(plan["test_files"]),
                                "caught": True,
                                "escaped": False,
                            }
                        )

                    if len(cases) % 10 == 0 or len(cases) == repo.target_cases:
                        esc_so_far = sum(1 for c in cases if c["escaped"])
                        fb_so_far = sum(1 for c in cases if not c["scoped"])
                        print(
                            f"  [{repo.name}] {len(cases)}/{repo.target_cases} breaking cases "
                            f"(escaped={esc_so_far}, fallback={fb_so_far})",
                            flush=True,
                        )
                finally:
                    restore_file(wt_root, rel_file)

            fallback_breakdown: Dict[str, int] = {}
            for c in cases:
                if not c["scoped"]:
                    r = c["fallback_reason"] or "unknown"
                    fallback_breakdown[r] = fallback_breakdown.get(r, 0) + 1

            total = len(cases)
            escaped_count = sum(1 for c in cases if c["escaped"])
            fallback_count = sum(1 for c in cases if not c["scoped"])
            return {
                "name": repo.name,
                "repo_url": repo.repo_url,
                "commit": commit,
                "language": repo.language,
                "breaking_cases": total,
                "scoped_runs": total - fallback_count,
                "fallback_runs": fallback_count,
                "fallback_rate": round(fallback_count / total, 4) if total else 0.0,
                "fallback_breakdown": fallback_breakdown,
                "escaped_defects": escaped_count,
                "escape_rate": round(escaped_count / total, 4) if total else 0.0,
                "cases": cases,
            }
        finally:
            run_cmd(
                ["git", "worktree", "remove", "--force", str(wt_root)],
                cwd=repo.local_path,
                timeout=30,
            )


def summarize_samples(samples_ms: List[float]) -> Dict[str, Any]:
    s = sorted(samples_ms)
    med = statistics.median(s)
    mean = statistics.mean(s)
    stdev = statistics.stdev(s) if len(s) > 1 else 0.0
    q1 = s[len(s) // 4]
    q3 = s[(3 * len(s)) // 4]
    iqr = q3 - q1
    noise_floor_pct = round((iqr / med) * 100.0, 2) if med > 0 else 0.0
    return {
        "n": len(s),
        "samples_ms": [round(x, 1) for x in samples_ms],
        "median_ms": round(med, 1),
        "mean_ms": round(mean, 1),
        "stdev_ms": round(stdev, 1),
        "iqr_ms": round(iqr, 1),
        "noise_floor_iqr_pct": noise_floor_pct,
    }


def time_command(cmd: List[str], cwd: Path, env: Optional[Dict[str, str]], warmup: int, repeats: int) -> Dict[str, Any]:
    for _ in range(warmup):
        run_cmd(cmd, cwd=cwd, env=env, timeout=180)
    samples: List[float] = []
    for _ in range(repeats):
        t0 = time.perf_counter()
        p = run_cmd(cmd, cwd=cwd, env=env, timeout=180)
        elapsed_ms = (time.perf_counter() - t0) * 1000.0
        if p.returncode != 0:
            raise RuntimeError(f"Timed command failed ({cmd}): {p.stderr[-300:]}")
        samples.append(elapsed_ms)
    return summarize_samples(samples)


def run_wall_time_trials(
    devmap_bin: str,
    nextest_bin: Optional[str],
    bench_root: Path,
    warmup: int = 1,
    repeats: int = 5,
) -> List[Dict[str, Any]]:
    trials: List[Dict[str, Any]] = []

    # 1. Rust: tokio-rs/bytes (full cargo test vs cargo nextest vs scoped CI:local)
    bytes_path = bench_root / "bytes"
    if bytes_path.is_dir():
        commit = git_head_sha(bytes_path)
        with tempfile.TemporaryDirectory(prefix="devmap-wt-bytes-") as tmp:
            wt = Path(tmp) / "wt"
            db = Path(tmp) / "devmap.sqlite"
            run_cmd(["git", "worktree", "add", "--detach", str(wt), commit], cwd=bytes_path, timeout=60)
            try:
                env = {"CARGO_TARGET_DIR": str(bytes_path / "target"), "CARGO_INCREMENTAL": "0"}
                run_cmd([devmap_bin, "--db", str(db), "--root", str(wt), "build", "."], cwd=wt, timeout=120)
                seed = "src/buf/limit.rs"
                aff = json.loads(
                    run_cmd([devmap_bin, "--db", str(db), "--root", str(wt), "--json", "affected", seed], cwd=wt, timeout=60).stdout
                )
                plan = plan_ci_from_affected([seed], aff, {"rust"})
                full_stats = time_command(["cargo", "test"], wt, env, warmup, repeats)
                nextest_stats = (
                    time_command([nextest_bin, "nextest", "run"], wt, env, warmup, repeats)
                    if nextest_bin
                    else None
                )
                if plan["scoped"]:
                    scoped_cmd = plan["commands"][0][1]
                    # Include `devmap affected` query overhead in scoped CI:local wall time
                    scoped_samples: List[float] = []
                    for i in range(warmup + repeats):
                        t0 = time.perf_counter()
                        run_cmd([devmap_bin, "--db", str(db), "--root", str(wt), "--json", "affected", seed], cwd=wt, timeout=60)
                        p = run_cmd(scoped_cmd, cwd=wt, env=env, timeout=120)
                        if p.returncode != 0:
                            raise RuntimeError(f"scoped rust cmd failed: {p.stderr[-200:]}")
                        if i >= warmup:
                            scoped_samples.append((time.perf_counter() - t0) * 1000.0)
                    scoped_stats = summarize_samples(scoped_samples)
                else:
                    scoped_stats = full_stats
                savings = round((1.0 - scoped_stats["median_ms"] / full_stats["median_ms"]) * 100.0, 2)
                trials.append(
                    {
                        "repo": "bytes",
                        "language": "rust",
                        "commit": commit,
                        "seed_file": seed,
                        "scoped": plan["scoped"],
                        "fallback_reason": plan["fallback_reason"],
                        "full_suite": full_stats,
                        "native_incremental": {"tool": "cargo nextest run", "stats": nextest_stats},
                        "scoped_ci_local": scoped_stats,
                        "savings_vs_full_pct": savings,
                    }
                )
            finally:
                run_cmd(["git", "worktree", "remove", "--force", str(wt)], cwd=bytes_path, timeout=30)

    # 2. TypeScript/TSX: pmndrs/zustand (full vitest vs vitest --changed vs scoped CI:local)
    zustand_path = bench_root / "zustand"
    if zustand_path.is_dir():
        commit = git_head_sha(zustand_path)
        with tempfile.TemporaryDirectory(prefix="devmap-wt-zustand-") as tmp:
            wt = Path(tmp) / "wt"
            db = Path(tmp) / "devmap.sqlite"
            run_cmd(["git", "worktree", "add", "--detach", str(wt), commit], cwd=zustand_path, timeout=60)
            try:
                os.symlink(zustand_path / "node_modules", wt / "node_modules")
                run_cmd([devmap_bin, "--db", str(db), "--root", str(wt), "build", "."], cwd=wt, timeout=120)
                seed = "src/vanilla/shallow.ts"
                # Touch seed with a harmless comment so `vitest --changed` sees an uncommitted change
                seed_abs = wt / seed
                orig = seed_abs.read_text(encoding="utf-8")
                seed_abs.write_text(orig + "\n// wall-time benchmark touch\n", encoding="utf-8")
                aff = json.loads(
                    run_cmd([devmap_bin, "--db", str(db), "--root", str(wt), "--json", "affected", seed], cwd=wt, timeout=60).stdout
                )
                plan = plan_ci_from_affected([seed], aff, {"frontend"})
                full_stats = time_command(["npx", "vitest", "run"], wt, None, warmup, repeats)
                changed_stats = time_command(["npx", "vitest", "run", "--changed"], wt, None, warmup, repeats)
                if plan["scoped"]:
                    scoped_cmd = plan["commands"][0][1]
                    scoped_samples = []
                    for i in range(warmup + repeats):
                        t0 = time.perf_counter()
                        run_cmd([devmap_bin, "--db", str(db), "--root", str(wt), "--json", "affected", seed], cwd=wt, timeout=60)
                        p = run_cmd(scoped_cmd, cwd=wt, timeout=120)
                        if p.returncode != 0:
                            raise RuntimeError(f"scoped vitest failed: {p.stderr[-200:]}")
                        if i >= warmup:
                            scoped_samples.append((time.perf_counter() - t0) * 1000.0)
                    scoped_stats = summarize_samples(scoped_samples)
                else:
                    scoped_stats = full_stats
                savings = round((1.0 - scoped_stats["median_ms"] / full_stats["median_ms"]) * 100.0, 2)
                trials.append(
                    {
                        "repo": "zustand",
                        "language": "typescript",
                        "commit": commit,
                        "seed_file": seed,
                        "scoped": plan["scoped"],
                        "fallback_reason": plan["fallback_reason"],
                        "full_suite": full_stats,
                        "native_incremental": {"tool": "vitest run --changed", "stats": changed_stats},
                        "scoped_ci_local": scoped_stats,
                        "savings_vs_full_pct": savings,
                    }
                )
            finally:
                run_cmd(["git", "worktree", "remove", "--force", str(wt)], cwd=zustand_path, timeout=30)

    # 3. Go: spf13/cobra (full go test -count=1 ./... vs scoped CI:local)
    cobra_path = bench_root / "cobra"
    if cobra_path.is_dir():
        commit = git_head_sha(cobra_path)
        with tempfile.TemporaryDirectory(prefix="devmap-wt-cobra-") as tmp:
            wt = Path(tmp) / "wt"
            db = Path(tmp) / "devmap.sqlite"
            run_cmd(["git", "worktree", "add", "--detach", str(wt), commit], cwd=cobra_path, timeout=60)
            try:
                run_cmd([devmap_bin, "--db", str(db), "--root", str(wt), "build", "."], cwd=wt, timeout=120)
                seed = "doc/md_docs.go"
                aff = json.loads(
                    run_cmd([devmap_bin, "--db", str(db), "--root", str(wt), "--json", "affected", seed], cwd=wt, timeout=60).stdout
                )
                plan = plan_ci_from_affected([seed], aff, {"go"})
                full_stats = time_command(["go", "test", "-count=1", "./..."], wt, None, warmup, repeats)
                if plan["scoped"]:
                    scoped_cmd = plan["commands"][0][1]
                    scoped_samples = []
                    for i in range(warmup + repeats):
                        t0 = time.perf_counter()
                        run_cmd([devmap_bin, "--db", str(db), "--root", str(wt), "--json", "affected", seed], cwd=wt, timeout=60)
                        p = run_cmd(scoped_cmd, cwd=wt, timeout=120)
                        if p.returncode != 0:
                            raise RuntimeError(f"scoped go test failed: {p.stderr[-200:]}")
                        if i >= warmup:
                            scoped_samples.append((time.perf_counter() - t0) * 1000.0)
                    scoped_stats = summarize_samples(scoped_samples)
                else:
                    scoped_stats = full_stats
                savings = round((1.0 - scoped_stats["median_ms"] / full_stats["median_ms"]) * 100.0, 2)
                trials.append(
                    {
                        "repo": "cobra",
                        "language": "go",
                        "commit": commit,
                        "seed_file": seed,
                        "scoped": plan["scoped"],
                        "fallback_reason": plan["fallback_reason"],
                        "full_suite": full_stats,
                        "native_incremental": None,
                        "scoped_ci_local": scoped_stats,
                        "savings_vs_full_pct": savings,
                    }
                )
            finally:
                run_cmd(["git", "worktree", "remove", "--force", str(wt)], cwd=cobra_path, timeout=30)

    return trials


def collect_tool_versions(devmap_bin: str, nextest_bin: Optional[str]) -> Dict[str, str]:
    versions: Dict[str, str] = {}
    cmds = [
        ("devmap", [devmap_bin, "--version"]),
        ("rustc", ["rustc", "--version"]),
        ("cargo", ["cargo", "--version"]),
        ("go", ["go", "version"]),
        ("node", ["node", "--version"]),
    ]
    if nextest_bin:
        cmds.append(("cargo_nextest", [nextest_bin, "--version"]))
    for k, cmd in cmds:
        p = subprocess.run(cmd, capture_output=True, text=True, timeout=15, check=False)
        versions[k] = (p.stdout or p.stderr).strip().splitlines()[0] if (p.stdout or p.stderr) else "unknown"
    return versions


def collect_hardware_info() -> Dict[str, Any]:
    mem_kb = 0
    try:
        with open("/proc/meminfo", encoding="utf-8") as fh:
            for line in fh:
                if line.startswith("MemTotal:"):
                    mem_kb = int(line.split()[1])
                    break
    except OSError:
        pass
    return {
        "os": platform.platform(),
        "machine": platform.machine(),
        "cpu_count": os.cpu_count(),
        "ram_gib": round(mem_kb / (1024 * 1024), 2) if mem_kb else None,
    }


def render_markdown(report: Dict[str, Any]) -> str:
    agg = report["aggregate"]
    gates = report["gates"]
    lines = [
        "# Scoped `CI:local` Git-Replay & Fault-Injection Calibration Report",
        "",
        f"- **Generated (UTC):** `{report['generated_at']}`",
        f"- **DevMap binary:** `{report['tool_versions'].get('devmap', 'unknown')}`",
        f"- **Hardware:** `{report['hardware'].get('os')}` · `{report['hardware'].get('cpu_count')}` vCPU · `{report['hardware'].get('ram_gib')} GiB RAM`",
        f"- **Tool versions:** " + ", ".join(f"`{k}={v}`" for k, v in report["tool_versions"].items() if k != "devmap"),
        f"- **Planner under test:** `DevCouncil/rust/devmap-cli/src/commands/affected.rs` + `GitPulse/src-tauri/src/ci_local.rs` (`plan_ci_from_affected`, `rust_scope`)",
        "",
        "## Gate Evaluation",
        "",
        "| Metric | Measured | Target Gate | Status |",
        "|---|---:|---:|---|",
        f"| Verified test-breaking mutations/commits | {agg['total_breaking_cases']} | `>= 100` | **{'PASS' if gates['min_cases_passed'] else 'FAIL'}** |",
        f"| Defect-escape rate | {agg['escape_rate'] * 100:.2f}% ({agg['total_escaped']}/{agg['total_breaking_cases']}) | `<= 5.0%` | **{'PASS' if gates['escape_gate_passed'] else 'FAIL'}** |",
        f"| Fail-closed fallback rate | {agg['fallback_rate'] * 100:.2f}% ({agg['total_fallbacks']}/{agg['total_breaking_cases']}) | `<= 30.0%` | **{'PASS' if gates['fallback_gate_passed'] else 'FAIL'}** |",
        f"| Median wall-time savings across timed trials | {agg['median_wall_time_savings_pct']:.1f}% | `>= 20.0%` | **{'PASS' if gates['wall_time_gate_passed'] else 'FAIL'}** |",
        "",
        "## Per-Repository Replay Breakdown",
        "",
        "| Repository | Pinned Commit | Language | Breaking Cases | Scoped Runs | Fallback Runs | Fallback Rate | Escaped Defects | Escape Rate |",
        "|---|---|---|---:|---:|---:|---:|---:|---:|",
    ]
    for r in report["replay_repos"]:
        lines.append(
            f"| [{r['name']}]({r['repo_url']}) | `{r['commit'][:12]}` | `{r['language']}` | {r['breaking_cases']} | {r['scoped_runs']} | {r['fallback_runs']} | {r['fallback_rate'] * 100:.1f}% | {r['escaped_defects']} | {r['escape_rate'] * 100:.1f}% |"
        )

    lines.extend([
        "",
        "## Fail-Closed Fallback Breakdown by Reason",
        "",
        "| Fallback Reason | Count | Share of All Runs |",
        "|---|---:|---:|",
    ])
    total_cases = max(1, agg["total_breaking_cases"])
    if agg["fallback_breakdown"]:
        for reason, cnt in sorted(agg["fallback_breakdown"].items(), key=lambda kv: -kv[1]):
            lines.append(f"| `{reason}` | {cnt} | {cnt / total_cases * 100:.1f}% |")
    else:
        lines.append("| *(none)* | 0 | 0.0% |")

    lines.extend([
        "",
        "## Repeated Wall-Time Trials (1 warmup + 5 measured runs)",
        "",
        "| Repo (`lang`) | Seed File | Full Suite Median (IQR / Noise) | Native Incremental Median (IQR) | Scoped `CI:local` Median (IQR) | Savings vs Full | Scoped? |",
        "|---|---|---:|---:|---:|---:|---|",
    ])
    for t in report["wall_time_trials"]:
        f = t["full_suite"]
        s = t["scoped_ci_local"]
        nat = t.get("native_incremental")
        if nat and nat.get("stats"):
            ns = nat["stats"]
            nat_str = f"`{nat['tool']}`: {ns['median_ms']:.0f} ms (IQR {ns['iqr_ms']:.0f} ms)"
        else:
            nat_str = "—"
        lines.append(
            f"| `{t['repo']}` (`{t['language']}`) | `{t['seed_file']}` | {f['median_ms']:.0f} ms (IQR {f['iqr_ms']:.0f} ms / {f['noise_floor_iqr_pct']:.1f}%) | {nat_str} | {s['median_ms']:.0f} ms (IQR {s['iqr_ms']:.0f} ms) | **{t['savings_vs_full_pct']:.1f}%** | {'yes' if t['scoped'] else 'fallback: ' + str(t['fallback_reason'])} |"
        )

    lines.append("")
    return "\n".join(lines)


def main() -> int:
    parser = argparse.ArgumentParser(description="Run CI:local git-replay & fault-injection benchmark.")
    parser.add_argument("--out-dir", type=Path, default=DEFAULT_OUT_DIR)
    parser.add_argument("--warmup", type=int, default=1)
    parser.add_argument("--repeats", type=int, default=5)
    args = parser.parse_args()

    devmap_bin = find_devmap_bin()
    nextest_bin = find_nextest_bin()
    bench_root = Path(os.environ.get("BENCH_REPOS_DIR", "/tmp/bench_repos"))

    repos = [
        ReplayRepo(
            name="bytes",
            repo_url="https://github.com/tokio-rs/bytes",
            local_path=bench_root / "bytes",
            language="rust",
            full_test_cmd=["cargo", "test"],
            target_cases=36,
            cargo_target_dir=bench_root / "bytes" / "target",
        ),
        ReplayRepo(
            name="zustand",
            repo_url="https://github.com/pmndrs/zustand",
            local_path=bench_root / "zustand",
            language="frontend",
            full_test_cmd=["npx", "vitest", "run"],
            target_cases=20,
        ),
        ReplayRepo(
            name="jotai",
            repo_url="https://github.com/pmndrs/jotai",
            local_path=bench_root / "jotai",
            language="frontend",
            full_test_cmd=["npx", "vitest", "run"],
            target_cases=16,
        ),
        ReplayRepo(
            name="cobra",
            repo_url="https://github.com/spf13/cobra",
            local_path=bench_root / "cobra",
            language="go",
            full_test_cmd=["go", "test", "-count=1", "./..."],
            target_cases=36,
        ),
        ReplayRepo(
            name="viper",
            repo_url="https://github.com/spf13/viper",
            local_path=bench_root / "viper",
            language="go",
            full_test_cmd=["go", "test", "-count=1", "./..."],
            target_cases=16,
        ),
    ]

    replay_results = []
    for repo in repos:
        if not repo.local_path.is_dir():
            print(f"[skip] {repo.name}: not found", file=sys.stderr)
            continue
        replay_results.append(replay_repo(repo, devmap_bin))

    wall_trials = run_wall_time_trials(
        devmap_bin, nextest_bin, bench_root, warmup=args.warmup, repeats=args.repeats
    )

    total_cases = sum(r["breaking_cases"] for r in replay_results)
    total_escaped = sum(r["escaped_defects"] for r in replay_results)
    total_fallbacks = sum(r["fallback_runs"] for r in replay_results)
    fb_breakdown: Dict[str, int] = {}
    for r in replay_results:
        for k, v in r["fallback_breakdown"].items():
            fb_breakdown[k] = fb_breakdown.get(k, 0) + v

    escape_rate = round(total_escaped / total_cases, 4) if total_cases else 0.0
    fallback_rate = round(total_fallbacks / total_cases, 4) if total_cases else 0.0
    savings_list = [t["savings_vs_full_pct"] for t in wall_trials]
    median_savings = round(statistics.median(savings_list), 2) if savings_list else 0.0

    gates = {
        "min_cases_passed": total_cases >= MIN_BREAKING_CASES,
        "escape_gate_passed": escape_rate <= ESCAPE_GATE_MAX_RATE,
        "fallback_gate_passed": fallback_rate <= FALLBACK_GATE_MAX_RATE,
        "wall_time_gate_passed": median_savings >= SAVINGS_GATE_MIN_RATE * 100.0,
    }

    report = {
        "schema_version": 1,
        "generated_at": dt.datetime.now(dt.timezone.utc).isoformat(),
        "tool_versions": collect_tool_versions(devmap_bin, nextest_bin),
        "hardware": collect_hardware_info(),
        "trial_config": {"warmup": args.warmup, "repeats": args.repeats},
        "aggregate": {
            "total_breaking_cases": total_cases,
            "total_scoped_runs": total_cases - total_fallbacks,
            "total_fallbacks": total_fallbacks,
            "fallback_rate": fallback_rate,
            "fallback_breakdown": fb_breakdown,
            "total_escaped": total_escaped,
            "escape_rate": escape_rate,
            "median_wall_time_savings_pct": median_savings,
        },
        "gates": gates,
        "replay_repos": replay_results,
        "wall_time_trials": wall_trials,
    }

    args.out_dir.mkdir(parents=True, exist_ok=True)
    json_path = args.out_dir / "summary.json"
    md_path = args.out_dir / "REPORT.md"
    json_path.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    md_path.write_text(render_markdown(report), encoding="utf-8")
    print(f"\nWrote {json_path} and {md_path}")
    print(json.dumps({"aggregate": report["aggregate"], "gates": gates}, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
