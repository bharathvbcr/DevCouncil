#!/usr/bin/env python3
"""Offline 3-repeat evaluation harness for DEVMAP_EXP_HYBRID_ENRICH=1.

The study is closed and the flag is gone, so `--devmap` must name a build from
before its removal; a binary that ignores the flag is refused, since both arms
would be the same.

Evaluates default DevMap (`DEVMAP_EXP_HYBRID_ENRICH=0`) vs selective hybrid
SCIP/LSP build-time enrichment (`DEVMAP_EXP_HYBRID_ENRICH=1`) on:
  1. The four-language subset of benchmarks/results/accuracy/20261221-multirepo/
     (BurntSushi/ripgrep, colinhacks/zod, pallets/click, apple/swift-argument-parser:
     40 breaking PRs and 20 bisect regressions, 3 deterministic repeats).
  2. The DevCouncil SCIP caller oracle
     (benchmarks/results/scip-oracle/devcouncil-combined.json, 3 repeats).

Never modifies frozen records under benchmarks/results/accuracy/20261221-multirepo/
or benchmarks/results/competition/20261221-sixtool-accuracy/.
"""
from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor, as_completed
from datetime import datetime, timezone
import json
from pathlib import Path
import statistics
import subprocess
import sys
import tempfile
import time
from typing import Any

REPO_ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(REPO_ROOT / "benchmarks"))
sys.path.insert(0, str(REPO_ROOT / "benchmarks" / "accuracy"))

import competition_bench as cb
import run_accuracy as ra

TARGET_REPOS = ("ripgrep", "zod", "click", "swift-argument-parser")
LSP_PASS_BUDGET_S = 90.0


def build_devmap_index(
    devmap_bin: Path,
    db_path: Path,
    worktree: Path,
    *,
    hybrid_enrich: bool,
    scip_index: Path | None = None,
    timeout: float = 180.0,
) -> dict[str, Any]:
    extra_env = {
        "DEVMAP_EXP_HYBRID_ENRICH": "1" if hybrid_enrich else "0",
    }
    if scip_index is not None:
        extra_env["DEVMAP_SCIP_INDEX"] = str(scip_index)
    t0 = time.perf_counter()
    try:
        proc = ra.run_cmd(
            [
                str(devmap_bin),
                "--db",
                str(db_path),
                "--root",
                str(worktree),
                "--json",
                "--progress",
                "never",
                "build",
                "--full",
            ],
            timeout=timeout,
            extra_env=extra_env,
        )
        wall = time.perf_counter() - t0
        data: dict[str, Any] = {}
        if proc.stdout.strip():
            try:
                data = json.loads(proc.stdout)
            except json.JSONDecodeError:
                data = {}
        if hybrid_enrich and proc.returncode == 0 and data.get("lsp") is None:
            raise SystemExit(
                f"{devmap_bin} ran no enrichment pass under DEVMAP_EXP_HYBRID_ENRICH=1: "
                "pass a build from before the flag was removed"
            )
        return {
            "rc": proc.returncode,
            "wall_s": round(wall, 4),
            "exceeded_90s": wall > LSP_PASS_BUDGET_S,
            "lsp": data.get("lsp"),
            "scip": data.get("scip"),
            "stderr_tail": (proc.stderr or "").strip()[-400:],
        }
    except subprocess.TimeoutExpired:
        wall = time.perf_counter() - t0
        return {
            "rc": -1,
            "wall_s": round(wall, 4),
            "exceeded_90s": True,
            "lsp": None,
            "scip": None,
            "stderr_tail": f"build timed out after {timeout}s",
        }


def aggregate_blast_arm(rows: list[dict[str, Any]]) -> dict[str, Any]:
    tp = sum(r["tp"] for r in rows)
    fp = sum(r["fp"] for r in rows)
    fn = sum(r["fn"] for r in rows)
    micro_p = tp / (tp + fp) if (tp + fp) > 0 else 0.0
    micro_r = tp / (tp + fn) if (tp + fn) > 0 else 0.0
    micro_f1 = (2 * micro_p * micro_r / (micro_p + micro_r)) if (micro_p + micro_r) > 0 else 0.0
    macro_p = statistics.mean(r["precision"] for r in rows) if rows else 0.0
    macro_r = statistics.mean(r["recall"] for r in rows) if rows else 0.0
    wi = sum(1 for r in rows if r["walk_incomplete"])
    query_walls = [r["query_wall_s"] for r in rows]
    build_walls = [r["build_wall_s"] for r in rows]
    exceeded = sum(1 for r in rows if r.get("exceeded_90s"))
    lsp_edges = sum(r.get("lsp_edges_added", 0) for r in rows)
    scip_edges = sum(r.get("scip_edges_added", 0) for r in rows)
    return {
        "cases": len(rows),
        "tp": tp,
        "fp": fp,
        "fn": fn,
        "micro_precision": round(micro_p, 4),
        "micro_recall": round(micro_r, 4),
        "micro_f1": round(micro_f1, 4),
        "macro_precision": round(macro_p, 4),
        "macro_recall": round(macro_r, 4),
        "walk_incomplete_count": wi,
        "walk_incomplete_rate": round(wi / len(rows), 4) if rows else 0.0,
        "median_query_wall_s": round(statistics.median(query_walls), 4) if query_walls else 0.0,
        "max_query_wall_s": round(max(query_walls), 4) if query_walls else 0.0,
        "median_build_wall_s": round(statistics.median(build_walls), 4) if build_walls else 0.0,
        "max_build_wall_s": round(max(build_walls), 4) if build_walls else 0.0,
        "builds_exceeding_90s": exceeded,
        "lsp_edges_added_total": lsp_edges,
        "scip_edges_added_total": scip_edges,
    }


def aggregate_suspects_arm(rows: list[dict[str, Any]]) -> dict[str, Any]:
    n = len(rows)
    hit1 = sum(1 for r in rows if r["rank"] == 1)
    hit5 = sum(1 for r in rows if r["rank"] is not None and r["rank"] <= 5)
    mrr = statistics.mean((1.0 / r["rank"]) if r["rank"] else 0.0 for r in rows) if n else 0.0
    walls = [r["query_wall_s"] for r in rows]
    build_walls = [r["build_wall_s"] for r in rows]
    return {
        "cases": n,
        "hit_at_1": round(hit1 / n, 4) if n else 0.0,
        "hit_at_5": round(hit5 / n, 4) if n else 0.0,
        "mrr": round(mrr, 4),
        "median_query_wall_s": round(statistics.median(walls), 4) if walls else 0.0,
        "median_build_wall_s": round(statistics.median(build_walls), 4) if build_walls else 0.0,
    }


def _load_oracle_manifest(
    manifest_path: Path, *, allow_unverified: bool = False
) -> tuple[dict[str, Any], str]:
    """The oracle, and whether its indexer digest was verified."""
    try:
        return cb.load_scip_manifest(manifest_path), "verified"
    except cb.BenchError as exc:
        if not allow_unverified or "no verified indexer digest" not in str(exc):
            raise
        return json.loads(manifest_path.read_text(encoding="utf-8")), "unverified indexer digest"


def eval_devcouncil_scip_oracle(
    devmap_bin: Path,
    manifest: dict[str, Any],
    repeats: int,
    scip_index: Path | None,
) -> dict[str, Any]:
    queries_by_sym: dict[str, set[str]] = {}
    for edge in manifest["edges"]:
        callee = edge["callee"]
        sym = callee["symbol"]
        query = callee.get("scip_symbol") or f"{callee['file']}::{sym}"
        queries_by_sym.setdefault(sym, set()).add(query)
    callees = sorted(queries_by_sym)
    results: dict[str, list[dict[str, Any]]] = {"baseline": [], "hybrid_enrich": []}

    with tempfile.TemporaryDirectory(prefix="devmap-oracle-eval-") as td:
        tmp = Path(td)
        for arm in ("baseline", "hybrid_enrich"):
            hybrid = arm == "hybrid_enrich"
            print(f"[oracle] arm={arm} starting...", flush=True)
            db = tmp / f"{arm}.sqlite"
            build_info = build_devmap_index(
                devmap_bin,
                db,
                REPO_ROOT,
                hybrid_enrich=hybrid,
                scip_index=scip_index if hybrid else None,
                timeout=300.0,
            )
            print(
                f"[oracle] arm={arm} built in {build_info['wall_s']}s "
                f"scip_edges={(build_info.get('scip') or {}).get('edges_added', 0)} "
                f"lsp_edges={(build_info.get('lsp') or {}).get('edges_added', 0)}",
                flush=True,
            )
            for rep in range(1, repeats + 1):
                observations: dict[str, dict[str, Any]] = {}
                query_walls: list[float] = []
                for sym in callees:
                    merged_returned: set[tuple[str, str]] = set()
                    any_incomplete = False
                    sym_ok = True
                    last_err = ""
                    for query_target in sorted(queries_by_sym[sym]):
                        t0 = time.perf_counter()
                        proc = ra.run_cmd(
                            [
                                str(devmap_bin),
                                "--db",
                                str(db),
                                "--root",
                                str(REPO_ROOT),
                                "--json",
                                "--progress",
                                "never",
                                "impact",
                                query_target,
                                "--depth",
                                "1",
                                "--budget",
                                "100000",
                            ],
                            timeout=30.0,
                        )
                        query_walls.append(time.perf_counter() - t0)
                        if proc.returncode == 0 and proc.stdout.strip():
                            try:
                                payload = json.loads(proc.stdout)
                            except json.JSONDecodeError:
                                payload = {}
                        else:
                            payload = {}
                        try:
                            returned, incomplete, _ = cb.callers_projection("devmap", sym, payload)
                            merged_returned |= returned
                            any_incomplete = any_incomplete or incomplete
                        except (cb.BenchError, ValueError, KeyError, TypeError, OSError) as exc:
                            sym_ok = False
                            last_err = str(exc)
                    if sym_ok:
                        observations[sym] = {
                            "status": "measured",
                            "returned": merged_returned,
                            "incomplete": any_incomplete,
                        }
                    else:
                        observations[sym] = {"status": "unverified", "error": last_err}
                scored = cb.score_stratified_callers(manifest, observations)
                print(
                    f"[oracle] arm={arm} rep={rep}: F1={scored['f1']} "
                    f"P={scored['precision']} R={scored['recall']} "
                    f"unverified={scored['unverified_cells']}",
                    flush=True,
                )
                results[arm].append(
                    {
                        "repeat": rep,
                        "build": build_info,
                        "median_query_wall_s": round(statistics.median(query_walls), 4),
                        "overall": {
                            "precision": scored["precision"],
                            "recall": scored["recall"],
                            "f1": scored["f1"],
                            "expected": scored["expected"],
                            "returned": scored["returned"],
                            "true_positives": scored["true_positives"],
                        },
                        "by_stratum": scored["by_stratum"],
                        "unverified_cells": scored["unverified_cells"],
                        "capped_answers": scored["capped_answers"],
                    }
                )
    return results


def _eval_single_repo(
    repo: str,
    devmap_bin: Path,
    repos_dir: Path,
    blast_cases: list[dict[str, Any]],
    suspects_cases: list[dict[str, Any]],
    repeats: int,
    tmp_root: Path,
) -> dict[str, Any]:
    wt = tmp_root / "worktrees" / repo
    wt.parent.mkdir(parents=True, exist_ok=True)
    ra.run_cmd(["git", "clone", "--quiet", str(repos_dir / repo), str(wt)], timeout=120.0)

    repo_out: dict[str, Any] = {
        "blast": {"baseline": {r: [] for r in range(1, repeats + 1)}, "hybrid_enrich": {r: [] for r in range(1, repeats + 1)}},
        "suspects": {"baseline": {r: [] for r in range(1, repeats + 1)}, "hybrid_enrich": {r: [] for r in range(1, repeats + 1)}},
    }

    for arm in ("baseline", "hybrid_enrich"):
        hybrid = arm == "hybrid_enrich"
        for idx, case in enumerate(blast_cases, 1):
            ra.ensure_clean_checkout(wt, case["parent_commit"])
            db = tmp_root / "dbs" / f"{repo}-{arm}-{case['case_id']}.sqlite"
            db.parent.mkdir(parents=True, exist_ok=True)
            build_info = build_devmap_index(
                devmap_bin, db, wt, hybrid_enrich=hybrid, timeout=150.0
            )
            lsp_info = build_info.get("lsp") or {}
            scip_info = build_info.get("scip") or {}
            gt = set(case["ground_truth_caller_files"])
            for rep in range(1, repeats + 1):
                imp = ra.run_devmap_impact(
                    devmap_bin, db, wt, case["symbol"], case["def_file"], qualified_first=True
                )
                prf = ra.compute_prf(set(imp["files"]), gt)
                repo_out["blast"][arm][rep].append(
                    {
                        "repeat": rep,
                        "case_id": case["case_id"],
                        "repo": repo,
                        "language": case["language"],
                        "build_wall_s": build_info["wall_s"],
                        "build_rc": build_info["rc"],
                        "exceeded_90s": build_info["exceeded_90s"],
                        "lsp_edges_added": int(lsp_info.get("edges_added", 0)),
                        "lsp_servers": [
                            {
                                "binary": s.get("binary"),
                                "ran": s.get("ran"),
                                "did_not_run": s.get("did_not_run"),
                                "edges_added": s.get("edges_added"),
                                "files_finished": s.get("files_finished"),
                                "files_considered": s.get("files_considered"),
                            }
                            for s in (lsp_info.get("servers") or [])
                        ],
                        "scip_edges_added": int(scip_info.get("edges_added", 0)),
                        "query_wall_s": round(imp["wall_s"], 4),
                        "walk_incomplete": bool(imp["walk_incomplete"]),
                        **prf,
                    }
                )
            print(
                f"[{repo}] blast {arm} {idx}/{len(blast_cases)} {case['case_id']}: "
                f"build={build_info['wall_s']}s lsp_edges={lsp_info.get('edges_added', 0)} "
                f"tp={repo_out['blast'][arm][1][-1]['tp']}/{len(gt)}",
                flush=True,
            )
            if db.exists():
                db.unlink()

        for idx, case in enumerate(suspects_cases, 1):
            ra.ensure_clean_checkout(wt, case["until_commit"])
            db = tmp_root / "dbs" / f"{repo}-{arm}-{case['case_id']}.sqlite"
            db.parent.mkdir(parents=True, exist_ok=True)
            build_info = build_devmap_index(
                devmap_bin, db, wt, hybrid_enrich=hybrid, timeout=150.0
            )
            for rep in range(1, repeats + 1):
                susp = ra.run_devmap_suspects(
                    devmap_bin,
                    db,
                    wt,
                    case["symptom_symbol"],
                    case["symptom_file"],
                    case["since_commit"],
                )
                ranked = susp["ranked_commits"]
                culprit = case["culprit_commit"]
                rank = (ranked.index(culprit) + 1) if culprit in ranked else None
                repo_out["suspects"][arm][rep].append(
                    {
                        "repeat": rep,
                        "case_id": case["case_id"],
                        "repo": repo,
                        "language": case["language"],
                        "build_wall_s": build_info["wall_s"],
                        "query_wall_s": round(susp["wall_s"], 4),
                        "rank": rank,
                        "refused": susp["refused"],
                        "complete": susp["complete"],
                    }
                )
            print(
                f"[{repo}] suspects {arm} {idx}/{len(suspects_cases)} {case['case_id']}: "
                f"build={build_info['wall_s']}s rank={repo_out['suspects'][arm][1][-1]['rank']}",
                flush=True,
            )
            if db.exists():
                db.unlink()

    return repo_out


def eval_four_repo_suite(
    devmap_bin: Path,
    repos_dir: Path,
    cases_dir: Path,
    repeats: int,
) -> dict[str, Any]:
    all_blast = json.loads((cases_dir / "blast_cases.json").read_text(encoding="utf-8"))
    all_suspects = json.loads((cases_dir / "suspects_cases.json").read_text(encoding="utf-8"))

    available_repos = [r for r in TARGET_REPOS if (repos_dir / r).is_dir()]
    missing_repos = [r for r in TARGET_REPOS if r not in available_repos]
    did_not_run_repos = {
        r: {
            "status": "did_not_run",
            "reason": "missing_corpus",
            "expected_path": str(repos_dir / r),
            "blast_cases": len([c for c in all_blast if c["repo"] == r]),
            "suspects_cases": len([c for c in all_suspects if c["repo"] == r]),
        }
        for r in missing_repos
    }
    if not available_repos:
        return {
            "status": "did_not_run",
            "did_not_run_repos": did_not_run_repos,
            "blast": {"baseline": [], "hybrid_enrich": []},
            "suspects": {"baseline": [], "hybrid_enrich": []},
        }

    by_repo_results: dict[str, dict[str, Any]] = {}
    with tempfile.TemporaryDirectory(prefix="devmap-hybrid-4repo-") as td:
        tmp = Path(td)
        with ThreadPoolExecutor(max_workers=min(4, len(available_repos))) as pool:
            futs = {
                pool.submit(
                    _eval_single_repo,
                    repo,
                    devmap_bin,
                    repos_dir,
                    [c for c in all_blast if c["repo"] == repo],
                    [c for c in all_suspects if c["repo"] == repo],
                    repeats,
                    tmp,
                ): repo
                for repo in available_repos
            }
            for fut in as_completed(futs):
                repo = futs[fut]
                by_repo_results[repo] = fut.result()

    out: dict[str, Any] = {
        "status": "partial" if missing_repos else "complete",
        "did_not_run_repos": did_not_run_repos,
        "blast": {"baseline": [], "hybrid_enrich": []},
        "suspects": {"baseline": [], "hybrid_enrich": []},
    }
    for arm in ("baseline", "hybrid_enrich"):
        for rep in range(1, repeats + 1):
            blast_rows = []
            suspects_rows = []
            for repo in available_repos:
                blast_rows.extend(by_repo_results[repo]["blast"][arm][rep])
                suspects_rows.extend(by_repo_results[repo]["suspects"][arm][rep])
            out["blast"][arm].append(
                {
                    "repeat": rep,
                    "overall": aggregate_blast_arm(blast_rows),
                    "by_repo": {
                        r: aggregate_blast_arm([x for x in blast_rows if x["repo"] == r])
                        for r in available_repos
                    },
                    "rows": blast_rows,
                }
            )
            out["suspects"][arm].append(
                {
                    "repeat": rep,
                    "overall": aggregate_suspects_arm(suspects_rows),
                    "by_repo": {
                        r: aggregate_suspects_arm([x for x in suspects_rows if x["repo"] == r])
                        for r in available_repos
                    },
                    "rows": suspects_rows,
                }
            )
    return out


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--devmap", type=Path, required=True, help="a build from before the flag was removed")
    ap.add_argument(
        "--allow-unverified-indexer",
        action="store_true",
        help="score against an oracle with no verified indexer digest, and record that in results.json",
    )
    ap.add_argument("--repos-dir", type=Path, default=Path("/tmp/accuracy-corpus"))
    ap.add_argument(
        "--cases-dir",
        type=Path,
        default=REPO_ROOT / "benchmarks/results/accuracy/20261221-multirepo",
    )
    ap.add_argument(
        "--scip-manifest",
        type=Path,
        default=REPO_ROOT / "benchmarks/results/scip-oracle/devcouncil-combined.json",
    )
    ap.add_argument("--devcouncil-scip-index", type=Path, default=None)
    ap.add_argument("--repeats", type=int, default=3)
    ap.add_argument("--out", type=Path, required=True)
    args = ap.parse_args()

    args.out.mkdir(parents=True, exist_ok=True)
    started = datetime.now(timezone.utc).isoformat()

    manifest, indexer_digest = _load_oracle_manifest(
        args.scip_manifest, allow_unverified=args.allow_unverified_indexer
    )
    oracle_results = eval_devcouncil_scip_oracle(
        args.devmap, manifest, args.repeats, args.devcouncil_scip_index
    )
    four_repo_results = eval_four_repo_suite(
        args.devmap, args.repos_dir, args.cases_dir, args.repeats
    )

    payload = {
        "schema_version": 1,
        "started_utc": started,
        "completed_utc": datetime.now(timezone.utc).isoformat(),
        "repeats": args.repeats,
        "devmap_bin": str(args.devmap),
        "devmap_sha256": ra.sha256_file(args.devmap),
        "scip_oracle": oracle_results,
        "scip_oracle_indexer_digest": indexer_digest,
        "four_repo_suite": four_repo_results,
    }
    (args.out / "results.json").write_text(
        json.dumps(payload, indent=2, sort_keys=True) + "\n", encoding="utf-8"
    )
    print(f"DONE: Wrote {args.out / 'results.json'}", flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
