#!/usr/bin/env python3
"""Offline semantic-conflict prediction benchmark harness (DEVMAP_EXP_SEMANTIC_CONFLICT).

Materializes every labeled merge-commit case from `corpus.json` into a fresh temporary
git repository, verifies `git merge-tree --write-tree` succeeds cleanly, builds a
scratch DevMap SQLite + CSR index (never mutating `.devcouncil/`), and evaluates:

  1. `git_merge_tree`  - textual 3-way merge baseline
  2. `baseline`        - `devmap merge-queue-plan` with `DEVMAP_EXP_SEMANTIC_CONFLICT=0`
  3. `exp_callgraph`   - `DEVMAP_EXP_SEMANTIC_CONFLICT=callgraph` (arXiv:2310.04269 ablation)
  4. `exp_alias`       - `DEVMAP_EXP_SEMANTIC_CONFLICT=alias` (arXiv:2507.20081 ablation)
  5. `exp_hybrid`      - `DEVMAP_EXP_SEMANTIC_CONFLICT=1` (combined static interference + scoped alias)

Zero network calls, zero paid API spend, strictly deterministic.
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Any


SCRIPT_DIR = Path(__file__).resolve().parent
REPO_ROOT = SCRIPT_DIR.parent.parent
DEFAULT_CORPUS = SCRIPT_DIR / "corpus.json"
DEFAULT_DEVMAP_CANDIDATES = [
    REPO_ROOT / "rust" / "target" / "release" / "devmap",
    REPO_ROOT / "rust" / "target" / "debug" / "devmap",
]

ARMS: list[tuple[str, str | None]] = [
    ("git_merge_tree", None),
    ("baseline", "0"),
    ("exp_callgraph", "callgraph"),
    ("exp_alias", "alias"),
    ("exp_hybrid", "1"),
]
ARM_MAP: dict[str, str | None] = dict(ARMS)


@dataclass
class CaseEval:
    case_id: str
    language: str
    label: str
    category: str
    predicted_conflict: bool
    timed_out: bool
    degraded: bool
    relation: str | None
    latency_ms: float
    advisory_links_count: int = 0


def resolve_arms(requested: list[str] | None) -> list[tuple[str, str | None]]:
    """Resolve requested --arm values (repeatable or comma-separated) in canonical order."""
    if not requested:
        return list(ARMS)
    names: list[str] = []
    for raw in requested:
        for part in raw.split(","):
            name = part.strip()
            if name:
                names.append(name)
    if not names:
        return list(ARMS)
    unknown = [n for n in names if n not in ARM_MAP]
    if unknown:
        valid = ", ".join(ARM_MAP.keys())
        raise ValueError(f"Unknown arm(s): {', '.join(unknown)}. Valid arms: {valid}")
    seen: set[str] = set()
    selected: list[tuple[str, str | None]] = []
    for n in names:
        if n not in seen:
            seen.add(n)
            selected.append((n, ARM_MAP[n]))
    return selected


def offline_env(extra: dict[str, str] | None = None) -> dict[str, str]:
    env = os.environ.copy()
    env.pop("DEVMAP_EXP_SEMANTIC_CONFLICT", None)
    env.pop("DEVMAP_EXP_CHANGE_RISK", None)
    env["GIT_TERMINAL_PROMPT"] = "0"
    env["GIT_CONFIG_GLOBAL"] = "/dev/null"
    env["GIT_AUTHOR_NAME"] = "DevCouncil Bench"
    env["GIT_AUTHOR_EMAIL"] = "bench@devcouncil.local"
    env["GIT_COMMITTER_NAME"] = "DevCouncil Bench"
    env["GIT_COMMITTER_EMAIL"] = "bench@devcouncil.local"
    env["GIT_AUTHOR_DATE"] = "2026-01-01T00:00:00Z"
    env["GIT_COMMITTER_DATE"] = "2026-01-01T00:00:00Z"
    if extra:
        env.update(extra)
    return env


def run_cmd(
    cmd: list[str],
    cwd: Path,
    env: dict[str, str],
    timeout_s: float = 15.0,
) -> tuple[int, str, str, bool, float]:
    t0 = time.perf_counter()
    try:
        proc = subprocess.run(
            cmd,
            cwd=str(cwd),
            env=env,
            capture_output=True,
            text=True,
            timeout=timeout_s,
            check=False,
        )
        elapsed_ms = (time.perf_counter() - t0) * 1000.0
        return proc.returncode, proc.stdout, proc.stderr, False, elapsed_ms
    except subprocess.TimeoutExpired:
        elapsed_ms = (time.perf_counter() - t0) * 1000.0
        return 124, "", "timeout", True, elapsed_ms


def write_files(repo: Path, files: dict[str, str]) -> None:
    for rel, content in sorted(files.items()):
        dest = repo / rel
        dest.parent.mkdir(parents=True, exist_ok=True)
        dest.write_text(content, encoding="utf-8")


def materialize_case_repo(case: dict[str, Any], work_dir: Path) -> tuple[Path, str]:
    repo = work_dir / case["id"]
    repo.mkdir(parents=True, exist_ok=True)
    env = offline_env()

    def git(*args: str) -> str:
        rc, out, err, timed_out, _ = run_cmd(["git", *args], repo, env)
        if timed_out or rc != 0:
            raise RuntimeError(f"git {' '.join(args)} failed ({rc}): {err}")
        return out.strip()

    git("init", "-b", "main")
    write_files(repo, case["base_files"])
    git("add", ".")
    git("commit", "-m", "base")
    base_sha = git("rev-parse", "HEAD")

    git("checkout", "-b", "left")
    write_files(repo, case["left_files"])
    git("add", ".")
    git("commit", "-m", "left")

    git("checkout", base_sha)
    git("checkout", "-b", "right")
    write_files(repo, case["right_files"])
    git("add", ".")
    git("commit", "-m", "right")

    git("checkout", "main")
    return repo, base_sha


def build_scratch_index(devmap_bin: Path, repo: Path, db_path: Path) -> None:
    env = offline_env()
    rc, _out, err, timed_out, _ = run_cmd(
        [str(devmap_bin), "--db", str(db_path), "build", "--root", str(repo)],
        repo,
        env,
        timeout_s=30.0,
    )
    if timed_out or rc != 0:
        raise RuntimeError(f"devmap build failed on {repo.name} ({rc}): {err}")


def eval_git_merge_tree(repo: Path) -> tuple[bool, bool, float]:
    env = offline_env()
    rc, _out, _err, timed_out, elapsed_ms = run_cmd(
        ["git", "merge-tree", "--write-tree", "left", "right"],
        repo,
        env,
        timeout_s=15.0,
    )
    # git merge-tree --write-tree exits 0 on clean merge, 1 on textual conflict.
    return (rc != 0 and not timed_out), timed_out, elapsed_ms


def eval_devmap_arm(
    devmap_bin: Path,
    repo: Path,
    db_path: Path,
    base_sha: str,
    flag_val: str,
    timeout_s: float = 15.0,
) -> tuple[bool, bool, bool, str | None, float, int]:
    env = offline_env({"DEVMAP_EXP_SEMANTIC_CONFLICT": flag_val})
    rc, out, _err, timed_out, elapsed_ms = run_cmd(
        [
            str(devmap_bin),
            "--db",
            str(db_path),
            "--json",
            "merge-queue-plan",
            "--base-ref",
            base_sha,
            "left",
            "right",
        ],
        repo,
        env,
        timeout_s=timeout_s,
    )
    if timed_out:
        return False, True, True, None, elapsed_ms, 0
    try:
        payload = json.loads(out)
    except json.JSONDecodeError:
        return False, False, True, None, elapsed_ms, 0
    # Handle envelope (`{answer: ...}` or direct report).
    report = payload.get("answer", payload) if isinstance(payload, dict) else {}
    status = report.get("status")
    degraded = status == "degraded"
    sem_status = report.get("experimental_semantic_conflict_status")
    if sem_status == "degraded_timeout":
        return False, True, True, None, elapsed_ms, 0
    has_conflicts = bool(report.get("has_conflicts"))
    matrix = report.get("conflict_matrix") or []
    relation = matrix[0].get("relation") if matrix else None
    advisory_links = report.get("advisory_links") or []
    advisory_links_count = len(advisory_links) if isinstance(advisory_links, list) else 0
    return has_conflicts, False, degraded, relation, elapsed_ms, advisory_links_count


def compute_metrics(evals: list[CaseEval]) -> dict[str, Any]:
    tp = fp = tn = fn = 0
    timeouts = 0
    degraded = 0
    advisory_links_total = 0
    advisory_cases_count = 0
    latencies = []
    for e in evals:
        latencies.append(e.latency_ms)
        if e.timed_out:
            timeouts += 1
        if e.degraded:
            degraded += 1
        advisory_links_total += e.advisory_links_count
        if e.advisory_links_count > 0:
            advisory_cases_count += 1
        is_pos = e.label == "semantic_conflict"
        if is_pos and e.predicted_conflict:
            tp += 1
        elif is_pos and not e.predicted_conflict:
            fn += 1
        elif not is_pos and e.predicted_conflict:
            fp += 1
        else:
            tn += 1

    precision = tp / (tp + fp) if (tp + fp) > 0 else 0.0
    recall = tp / (tp + fn) if (tp + fn) > 0 else 0.0
    f1 = (2 * precision * recall / (precision + recall)) if (precision + recall) > 0 else 0.0
    fpr = fp / (fp + tn) if (fp + tn) > 0 else 0.0
    timeout_rate = timeouts / len(evals) if evals else 0.0
    median_ms = statistics.median(latencies) if latencies else 0.0
    sorted_lat = sorted(latencies)
    p95_idx = min(len(sorted_lat) - 1, int(0.95 * (len(sorted_lat) - 1))) if sorted_lat else 0
    p95_ms = sorted_lat[p95_idx] if sorted_lat else 0.0
    return {
        "n": len(evals),
        "tp": tp,
        "fp": fp,
        "tn": tn,
        "fn": fn,
        "precision": round(precision, 4),
        "recall": round(recall, 4),
        "f1": round(f1, 4),
        "fpr": round(fpr, 4),
        "timeout_rate": round(timeout_rate, 4),
        "degraded_count": degraded,
        "advisory_links_total": advisory_links_total,
        "advisory_cases_count": advisory_cases_count,
        "median_latency_ms": round(median_ms, 2),
        "p95_latency_ms": round(p95_ms, 2),
    }


def resolve_devmap_bin(explicit: str | None) -> Path:
    if explicit:
        p = Path(explicit).resolve()
        if not p.is_file():
            raise FileNotFoundError(f"devmap binary not found at {p}")
        return p
    for cand in DEFAULT_DEVMAP_CANDIDATES:
        if cand.is_file():
            return cand
    raise FileNotFoundError(
        "devmap binary not found; build with `cargo build -p devmap-cli` or pass --devmap"
    )


def compute_deltas(arm_results: dict[str, dict[str, Any]]) -> dict[str, float]:
    deltas: dict[str, float] = {}
    if "baseline" in arm_results and "exp_hybrid" in arm_results:
        base_m = arm_results["baseline"]["overall"]
        hyb_m = arm_results["exp_hybrid"]["overall"]
        deltas["hybrid_vs_baseline_f1"] = round(hyb_m["f1"] - base_m["f1"], 4)
        deltas["hybrid_vs_baseline_fpr_pp"] = round((hyb_m["fpr"] - base_m["fpr"]) * 100.0, 2)
    if "exp_hybrid" in arm_results and "exp_callgraph" in arm_results:
        hyb_m = arm_results["exp_hybrid"]["overall"]
        cg_m = arm_results["exp_callgraph"]["overall"]
        deltas["hybrid_vs_callgraph_fpr_pp"] = round((hyb_m["fpr"] - cg_m["fpr"]) * 100.0, 2)
    if "exp_alias" in arm_results and "exp_callgraph" in arm_results:
        deltas["alias_vs_callgraph_recall_delta"] = round(
            arm_results["exp_alias"]["overall"]["recall"]
            - arm_results["exp_callgraph"]["overall"]["recall"],
            4,
        )
    return deltas


def evaluate_thresholds(
    report: dict[str, Any],
    max_fpr: float | None = None,
    min_recall: float | None = None,
    max_timeout_rate: float | None = None,
) -> list[str]:
    """Check evaluated devmap arms against optional FPR, recall, and timeout-rate gates."""
    if max_fpr is None and min_recall is None and max_timeout_rate is None:
        return []
    arms = report.get("arms") or {}
    gated_arms = [name for name in arms if name != "git_merge_tree"]
    if not gated_arms:
        gated_arms = list(arms.keys())
    violations: list[str] = []
    for arm_name in gated_arms:
        overall = arms[arm_name]["overall"]
        if max_fpr is not None and overall["fpr"] > max_fpr:
            violations.append(
                f"arm={arm_name}: blocking FPR {overall['fpr']:.4f} exceeds --max-fpr {max_fpr:.4f}"
            )
        if min_recall is not None and overall["recall"] < min_recall:
            violations.append(
                f"arm={arm_name}: recall {overall['recall']:.4f} is below --min-recall {min_recall:.4f}"
            )
        if max_timeout_rate is not None and overall["timeout_rate"] > max_timeout_rate:
            violations.append(
                f"arm={arm_name}: timeout_rate {overall['timeout_rate']:.4f} exceeds --max-timeout-rate {max_timeout_rate:.4f}"
            )
    return violations


def run_study(
    corpus_path: Path,
    devmap_bin: Path,
    repeats: int,
    arms: list[tuple[str, str | None]] | None = None,
) -> dict[str, Any]:
    corpus = json.loads(corpus_path.read_text(encoding="utf-8"))
    cases = corpus["cases"]
    selected_arms = arms if arms is not None else list(ARMS)
    needs_devmap_index = any(flag_val is not None for _, flag_val in selected_arms)

    tmp_root = Path(tempfile.mkdtemp(prefix="devmap-semconflict-bench-"))
    try:
        # Materialize each case once into a scratch repo + scratch SQLite DB.
        materialized: list[tuple[dict[str, Any], Path, Path, str]] = []
        for case in cases:
            repo, base_sha = materialize_case_repo(case, tmp_root / "repos")
            db_path = tmp_root / "dbs" / f"{case['id']}.sqlite"
            if needs_devmap_index:
                db_path.parent.mkdir(parents=True, exist_ok=True)
                build_scratch_index(devmap_bin, repo, db_path)
            materialized.append((case, repo, db_path, base_sha))

        arm_results: dict[str, dict[str, Any]] = {}
        for arm_name, flag_val in selected_arms:
            repeat_medians: list[float] = []
            last_evals: list[CaseEval] = []
            for _rep in range(repeats):
                rep_evals: list[CaseEval] = []
                for case, repo, db_path, base_sha in materialized:
                    if flag_val is None:
                        pred, timed_out, lat_ms = eval_git_merge_tree(repo)
                        degraded = False
                        relation = "git_merge_tree" if pred else None
                        advisory_count = 0
                    else:
                        pred, timed_out, degraded, relation, lat_ms, advisory_count = eval_devmap_arm(
                            devmap_bin, repo, db_path, base_sha, flag_val
                        )
                    rep_evals.append(
                        CaseEval(
                            case_id=case["id"],
                            language=case["language"],
                            label=case["label"],
                            category=case["category"],
                            predicted_conflict=pred,
                            timed_out=timed_out,
                            degraded=degraded,
                            relation=relation,
                            latency_ms=lat_ms,
                            advisory_links_count=advisory_count,
                        )
                    )
                repeat_medians.append(statistics.median([e.latency_ms for e in rep_evals]))
                last_evals = rep_evals

            overall = compute_metrics(last_evals)
            median_of_medians = statistics.median(repeat_medians)
            mad = statistics.median([abs(x - median_of_medians) for x in repeat_medians])
            overall["repeated_median_latency_ms"] = round(median_of_medians, 2)
            overall["latency_noise_floor_mad_ms"] = round(mad, 2)
            overall["repeat_medians_ms"] = [round(x, 2) for x in repeat_medians]

            by_lang: dict[str, Any] = {}
            for lang in sorted({c["language"] for c in cases}):
                by_lang[lang] = compute_metrics([e for e in last_evals if e.language == lang])

            arm_results[arm_name] = {
                "overall": overall,
                "by_language": by_lang,
                "per_case": [
                    {
                        "id": e.case_id,
                        "language": e.language,
                        "label": e.label,
                        "category": e.category,
                        "predicted_conflict": e.predicted_conflict,
                        "relation": e.relation,
                        "advisory_links_count": e.advisory_links_count,
                        "timed_out": e.timed_out,
                        "latency_ms": round(e.latency_ms, 2),
                    }
                    for e in last_evals
                ],
            }

        deltas = compute_deltas(arm_results)

        return {
            "corpus_id": corpus["corpus_id"],
            "cases_total": len(cases),
            "repeats": repeats,
            "devmap_bin": str(devmap_bin),
            "arms": arm_results,
            "deltas": deltas,
        }
    finally:
        shutil.rmtree(tmp_root, ignore_errors=True)


def print_summary_table(report: dict[str, Any]) -> None:
    print(
        f"Corpus: {report['corpus_id']} (n={report['cases_total']}, repeats={report['repeats']})"
    )
    print(
        f"{'Arm':<16} {'Prec':>6} {'Rec':>6} {'F1':>6} {'FPR':>6} {'Adv':>5} {'TO%':>6} "
        f"{'Med(ms)':>8} {'MAD(ms)':>8} {'p95(ms)':>8}"
    )
    print("-" * 88)
    for arm_name, arm_data in report["arms"].items():
        m = arm_data["overall"]
        adv_total = m.get("advisory_links_total", 0)
        print(
            f"{arm_name:<16} {m['precision']:>6.4f} {m['recall']:>6.4f} {m['f1']:>6.4f} "
            f"{m['fpr']:>6.4f} {adv_total:>5d} {m['timeout_rate']*100:>5.1f}% "
            f"{m['repeated_median_latency_ms']:>8.2f} {m['latency_noise_floor_mad_ms']:>8.2f} "
            f"{m['p95_latency_ms']:>8.2f}"
        )
    d = report.get("deltas") or {}
    if "hybrid_vs_baseline_f1" in d:
        print("-" * 88)
        print(
            f"Hybrid vs Baseline F1 gain: {d['hybrid_vs_baseline_f1']:+.4f} | "
            f"FPR delta: {d['hybrid_vs_baseline_fpr_pp']:+.2f} pp | "
            f"Hybrid vs CallGraph FPR delta: {d.get('hybrid_vs_callgraph_fpr_pp', 0.0):+.2f} pp"
        )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Offline semantic conflict study benchmark")
    parser.add_argument("--corpus", type=Path, default=DEFAULT_CORPUS)
    parser.add_argument("--devmap", type=str, default=None)
    parser.add_argument("--repeats", type=int, default=5)
    parser.add_argument(
        "--arm",
        action="append",
        default=None,
        help="Arm(s) to evaluate (repeatable or comma-separated). Default: all arms.",
    )
    parser.add_argument(
        "--max-fpr",
        type=float,
        default=None,
        help="Fail with exit code 1 if any gated arm exceeds this blocking FPR ceiling (0.0-1.0).",
    )
    parser.add_argument(
        "--min-recall",
        type=float,
        default=None,
        help="Fail with exit code 1 if any gated arm drops below this recall floor (0.0-1.0).",
    )
    parser.add_argument(
        "--max-timeout-rate",
        type=float,
        default=None,
        help="Fail with exit code 1 if any gated arm exceeds this timeout-rate ceiling (0.0-1.0).",
    )
    parser.add_argument("--json-out", type=Path, default=None)
    args = parser.parse_args(argv)

    try:
        selected_arms = resolve_arms(args.arm)
    except ValueError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 2

    devmap_bin = resolve_devmap_bin(args.devmap)
    report = run_study(args.corpus, devmap_bin, max(1, args.repeats), arms=selected_arms)
    print_summary_table(report)
    if args.json_out:
        args.json_out.parent.mkdir(parents=True, exist_ok=True)
        args.json_out.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")

    violations = evaluate_thresholds(
        report,
        max_fpr=args.max_fpr,
        min_recall=args.min_recall,
        max_timeout_rate=args.max_timeout_rate,
    )
    if violations:
        for v in violations:
            print(f"THRESHOLD GATE FAILED: {v}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
