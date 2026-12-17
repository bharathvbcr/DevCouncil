#!/usr/bin/env python3
"""Multi-repo blast-radius and regression-suspects accuracy benchmark runner.

Evaluates DevMap (`devmap impact`, `devmap blast`, `devmap suspects` +
`waylode_codeintel_suspects` envelope parity) against strong baselines (`rg`,
LSP `textDocument/references`, and `git blame` recency) on pinned external
non-owner repositories using clean, frozen worktrees with no network access
during measurement.
"""
from __future__ import annotations

import argparse
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import shutil
import statistics
import subprocess
import sys
import tempfile
import threading
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))
from lsp_client import query_lsp_references, resolve_lsp_binary

EXCLUDED_OWNER_REPOS = frozenset({"gitpulse", "devcouncil", "manvi", "portfolio-vbcr"})
FATAL_SUSPECT_KINDS = frozenset({"symptom_not_found", "git_unavailable", "graph_empty"})

BLAST_RECALL_THRESHOLD = 0.80
BLAST_INCOMPLETE_THRESHOLD = 0.50


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def offline_env(extra_env: dict[str, str] | None = None) -> dict[str, str]:
    extra_path = "/tmp/lsp-tools/bin:/tmp/lsp-tools/node_modules/.bin"
    env = {
        **os.environ,
        "PATH": f"{extra_path}{os.pathsep}{os.environ.get('PATH', '')}",
        "GIT_TERMINAL_PROMPT": "0",
        "GIT_CONFIG_GLOBAL": "/dev/null",
        "GOPROXY": "off",
        "CARGO_NET_OFFLINE": "true",
        "NO_PROXY": "*",
    }
    if extra_env:
        env.update(extra_env)
    return env


def run_cmd(
    cmd: list[str],
    cwd: Path | None = None,
    timeout: float = 60.0,
    extra_env: dict[str, str] | None = None,
) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        cmd,
        cwd=str(cwd) if cwd else None,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        env=offline_env(extra_env),
        timeout=timeout,
    )


def run_cmd_measured(
    cmd: list[str],
    cwd: Path | None = None,
    timeout: float = 120.0,
    extra_env: dict[str, str] | None = None,
) -> dict:
    """Run a command with offline env, measuring wall-time and peak child RSS (MiB)."""
    t0 = time.perf_counter()
    proc = subprocess.Popen(
        cmd,
        cwd=str(cwd) if cwd else None,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        env=offline_env(extra_env),
    )
    out_chunks: list[bytes] = []
    err_chunks: list[bytes] = []

    def _drain(pipe, sink: list[bytes]) -> None:
        if pipe is None:
            return
        try:
            sink.append(pipe.read())
        finally:
            pipe.close()

    t_out = threading.Thread(target=_drain, args=(proc.stdout, out_chunks), daemon=True)
    t_err = threading.Thread(target=_drain, args=(proc.stderr, err_chunks), daemon=True)
    t_out.start()
    t_err.start()

    timed_out = False
    deadline = t0 + timeout
    rusage = None
    status = 0
    while True:
        pid, st, ru = os.wait4(proc.pid, os.WNOHANG)
        if pid == proc.pid:
            status = st
            rusage = ru
            break
        if time.perf_counter() >= deadline:
            timed_out = True
            proc.kill()
            _, status, rusage = os.wait4(proc.pid, 0)
            break
        time.sleep(0.02)

    proc.returncode = os.waitstatus_to_exitcode(status)
    t_out.join(timeout=5.0)
    t_err.join(timeout=5.0)
    wall_s = time.perf_counter() - t0

    peak_rss_mb: float | None = None
    if rusage is not None and rusage.ru_maxrss > 0:
        divisor = (1024.0 * 1024.0) if sys.platform == "darwin" else 1024.0
        peak_rss_mb = round(rusage.ru_maxrss / divisor, 2)

    return {
        "returncode": proc.returncode,
        "stdout": b"".join(out_chunks).decode("utf-8", errors="replace"),
        "stderr": b"".join(err_chunks).decode("utf-8", errors="replace"),
        "wall_s": wall_s,
        "peak_rss_mb": peak_rss_mb,
        "timed_out": timed_out,
    }


def parse_lsp_build_report(build_res: dict, expected_server: str | None = None) -> dict:
    """Parse structured `--lsp` status from `devmap build --json --lsp` output."""
    if build_res.get("timed_out"):
        return {
            "lsp_ran": False,
            "did_not_run": True,
            "did_not_run_reasons": ["subprocess_timeout"],
            "lsp_edges_added": 0,
            "lsp_sites_resolved": 0,
            "lsp_sites_left_unresolved": None,
            "lsp_reused_files": 0,
            "lsp_reused_edges": 0,
            "lsp_reused_sites": 0,
            "lsp_servers": [],
        }

    data: dict = {}
    if build_res.get("returncode") == 0 and (build_res.get("stdout") or "").strip():
        try:
            data = json.loads(build_res["stdout"])
        except json.JSONDecodeError:
            data = {}

    lsp = data.get("lsp")
    if not isinstance(lsp, dict):
        reason = "build_failed" if build_res.get("returncode") != 0 else "missing_lsp_report"
        return {
            "lsp_ran": False,
            "did_not_run": True,
            "did_not_run_reasons": [reason],
            "lsp_edges_added": 0,
            "lsp_sites_resolved": 0,
            "lsp_sites_left_unresolved": None,
            "lsp_reused_files": 0,
            "lsp_reused_edges": 0,
            "lsp_reused_sites": 0,
            "lsp_servers": [],
        }

    servers = [s for s in (lsp.get("servers") or []) if isinstance(s, dict)]
    primary_servers = (
        [s for s in servers if s.get("binary") == expected_server]
        if expected_server
        else servers
    )
    eval_servers = primary_servers if primary_servers else ([] if expected_server else servers)
    did_not_run_reasons = [
        f"{s.get('binary', 'unknown')}: {s['did_not_run']}"
        for s in eval_servers
        if s.get("did_not_run")
    ]
    reused_files = int(lsp.get("reused_files") or 0)
    reused_edges = int(lsp.get("reused_edges") or 0)
    reused_sites = int(lsp.get("reused_sites") or 0)
    any_server_ran = any(bool(s.get("ran")) for s in eval_servers)
    did_not_run = bool(did_not_run_reasons)
    lsp_ran = (not did_not_run) and (any_server_ran or reused_files > 0)

    compact_servers = [
        {
            "binary": s.get("binary"),
            "version": s.get("version"),
            "ran": bool(s.get("ran")),
            "did_not_run": s.get("did_not_run"),
            "files_considered": int(s.get("files_considered") or 0),
            "files_finished": int(s.get("files_finished") or 0),
            "edges_added": int(s.get("edges_added") or 0),
        }
        for s in servers
    ]
    return {
        "lsp_ran": lsp_ran,
        "did_not_run": did_not_run,
        "did_not_run_reasons": did_not_run_reasons,
        "lsp_edges_added": int(lsp.get("edges_added") or 0),
        "lsp_sites_resolved": int(lsp.get("sites_resolved") or 0),
        "lsp_sites_left_unresolved": (
            int(lsp["sites_left_unresolved"]) if lsp.get("sites_left_unresolved") is not None else None
        ),
        "lsp_reused_files": reused_files,
        "lsp_reused_edges": reused_edges,
        "lsp_reused_sites": reused_sites,
        "lsp_servers": compact_servers,
    }


def remove_sqlite_store(db_path: Path) -> None:
    for suffix in ("", "-wal", "-shm"):
        Path(f"{db_path}{suffix}").unlink(missing_ok=True)


def copy_sqlite_and_state(src_db: Path, dst_db: Path, src_state: Path, dst_state: Path) -> None:
    remove_sqlite_store(dst_db)
    for suffix in ("", "-wal", "-shm"):
        s = Path(f"{src_db}{suffix}")
        if s.exists():
            shutil.copy2(s, Path(f"{dst_db}{suffix}"))
    if dst_state.exists():
        shutil.rmtree(dst_state)
    if src_state.is_dir():
        shutil.copytree(src_state, dst_state)
    else:
        dst_state.mkdir(parents=True, exist_ok=True)


def ensure_clean_checkout(worktree: Path, commit: str) -> None:
    run_cmd(["git", "-C", str(worktree), "checkout", "--detach", "--force", commit])
    run_cmd(["git", "-C", str(worktree), "clean", "-fdx"])
    st = run_cmd(["git", "-C", str(worktree), "status", "--porcelain"]).stdout.strip()
    if st:
        raise RuntimeError(f"worktree {worktree} is not clean after checkout {commit}: {st[:200]}")


def compute_prf(predicted: set[str], ground_truth: set[str]) -> dict[str, float | int]:
    tp = len(predicted & ground_truth)
    fp = len(predicted - ground_truth)
    fn = len(ground_truth - predicted)
    precision = tp / (tp + fp) if (tp + fp) > 0 else (1.0 if not ground_truth else 0.0)
    recall = tp / (tp + fn) if (tp + fn) > 0 else 1.0
    f1 = (2 * precision * recall / (precision + recall)) if (precision + recall) > 0 else 0.0
    return {
        "tp": tp,
        "fp": fp,
        "fn": fn,
        "precision": precision,
        "recall": recall,
        "f1": f1,
    }


def aggregate_blast_arm(rows: list[dict], arm: str) -> dict:
    valid_rows = [r for r in rows if arm in r]
    n = len(valid_rows)
    if n == 0:
        return {"cases": 0}
    tp = sum(r[arm]["tp"] for r in valid_rows)
    fp = sum(r[arm]["fp"] for r in valid_rows)
    fn = sum(r[arm]["fn"] for r in valid_rows)
    micro_p = tp / (tp + fp) if (tp + fp) > 0 else 0.0
    micro_r = tp / (tp + fn) if (tp + fn) > 0 else 0.0
    micro_f1 = (2 * micro_p * micro_r / (micro_p + micro_r)) if (micro_p + micro_r) > 0 else 0.0
    macro_p = statistics.mean(r[arm]["precision"] for r in valid_rows)
    macro_r = statistics.mean(r[arm]["recall"] for r in valid_rows)
    macro_f1 = statistics.mean(r[arm]["f1"] for r in valid_rows)
    walls = [r[arm]["wall_s"] for r in valid_rows if r[arm].get("wall_s") is not None]
    out: dict = {
        "cases": n,
        "tp": tp,
        "fp": fp,
        "fn": fn,
        "micro_precision": round(micro_p, 4),
        "micro_recall": round(micro_r, 4),
        "micro_f1": round(micro_f1, 4),
        "macro_precision": round(macro_p, 4),
        "macro_recall": round(macro_r, 4),
        "macro_f1": round(macro_f1, 4),
        "median_wall_s": round(statistics.median(walls), 4) if walls else None,
    }
    if arm in ("devmap_impact", "devmap_impact_lsp"):
        wi = sum(1 for r in valid_rows if r[arm].get("walk_incomplete"))
        unavail = sum(1 for r in valid_rows if r[arm].get("unavailable"))
        trunc = sum(1 for r in valid_rows if r[arm].get("truncated"))
        out["walk_incomplete_count"] = wi
        out["walk_incomplete_rate"] = round(wi / n, 4)
        out["unavailable_count"] = unavail
        out["unavailable_rate"] = round(unavail / n, 4)
        out["truncated_count"] = trunc
    elif arm in ("devmap_blast", "devmap_blast_lsp"):
        cf = sum(1 for r in valid_rows if r[arm].get("complete") is False)
        wi = sum(1 for r in valid_rows if r[arm].get("walk_incomplete"))
        sc = sum(1 for r in valid_rows if r[arm].get("seeds_capped"))
        cu = sum(1 for r in valid_rows if r[arm].get("change_unattributed"))
        out["complete_false_count"] = cf
        out["complete_false_rate"] = round(cf / n, 4)
        out["walk_incomplete_count"] = wi
        out["walk_incomplete_rate"] = round(wi / n, 4)
        out["seeds_capped_count"] = sc
        out["seeds_capped_rate"] = round(sc / n, 4)
        out["change_unattributed_count"] = cu
        out["change_unattributed_rate"] = round(cu / n, 4)
    elif arm == "lsp":
        ok_n = sum(1 for r in valid_rows if r[arm].get("ok"))
        out["lsp_ok_count"] = ok_n
        out["lsp_ok_rate"] = round(ok_n / n, 4)

    if arm in ("devmap_impact", "devmap_blast", "devmap_impact_lsp", "devmap_blast_lsp"):
        build_walls = [r[arm]["build_wall_s"] for r in valid_rows if r[arm].get("build_wall_s") is not None]
        build_rss = [r[arm]["build_peak_rss_mb"] for r in valid_rows if r[arm].get("build_peak_rss_mb") is not None]
        if build_walls:
            out["build_median_wall_s"] = round(statistics.median(build_walls), 4)
            out["build_max_wall_s"] = round(max(build_walls), 4)
        if build_rss:
            out["build_peak_rss_mb_median"] = round(statistics.median(build_rss), 2)
            out["build_peak_rss_mb_max"] = round(max(build_rss), 2)

    if arm in ("devmap_impact_lsp", "devmap_blast_lsp"):
        ran_rows = [r[arm] for r in valid_rows if r[arm].get("lsp_ran") and not r[arm].get("did_not_run")]
        dnr_rows = [r[arm] for r in valid_rows if r[arm].get("did_not_run")]
        reason_counts = Counter(
            reason
            for m in dnr_rows
            for reason in (m.get("did_not_run_reasons") or ["unknown"])
        )
        out["lsp_ran_count"] = len(ran_rows)
        out["lsp_ran_rate"] = round(len(ran_rows) / n, 4)
        out["did_not_run_count"] = len(dnr_rows)
        out["did_not_run_rate"] = round(len(dnr_rows) / n, 4)
        out["did_not_run_reasons"] = dict(sorted(reason_counts.items()))
        # Only compute edge/site/reuse stats over cases where LSP actually ran (or served cache);
        # never count did-not-run cases as zero-edge runs.
        if ran_rows:
            edges = [int(m.get("lsp_edges_added") or 0) for m in ran_rows]
            sites = [int(m.get("lsp_sites_resolved") or 0) for m in ran_rows]
            reused_files = [int(m.get("lsp_reused_files") or 0) for m in ran_rows]
            reused_edges = [int(m.get("lsp_reused_edges") or 0) for m in ran_rows]
            out["lsp_edges_added_total"] = sum(edges)
            out["lsp_edges_added_median"] = round(statistics.median(edges), 2)
            out["lsp_sites_resolved_total"] = sum(sites)
            out["lsp_reused_files_total"] = sum(reused_files)
            out["lsp_reused_files_median"] = round(statistics.median(reused_files), 2)
            out["lsp_reused_edges_total"] = sum(reused_edges)
        else:
            out["lsp_edges_added_total"] = None
            out["lsp_edges_added_median"] = None
            out["lsp_sites_resolved_total"] = None
            out["lsp_reused_files_total"] = None
            out["lsp_reused_files_median"] = None
            out["lsp_reused_edges_total"] = None
    return out


def compute_rank_metrics(ranked_commits: list[str], culprit: str) -> dict:
    rank: int | None = None
    for idx, sha in enumerate(ranked_commits, start=1):
        if sha == culprit or sha.startswith(culprit) or culprit.startswith(sha):
            rank = idx
            break
    return {
        "rank": rank,
        "hit_at_1": 1 if rank == 1 else 0,
        "hit_at_5": 1 if (rank is not None and rank <= 5) else 0,
        "rr": (1.0 / rank) if rank is not None else 0.0,
        "candidates": len(ranked_commits),
    }


def aggregate_suspects_arm(rows: list[dict], arm: str) -> dict:
    n = len(rows)
    if n == 0:
        return {"cases": 0}
    hit1 = sum(r[arm]["hit_at_1"] for r in rows)
    hit5 = sum(r[arm]["hit_at_5"] for r in rows)
    mrr = statistics.mean(r[arm]["rr"] for r in rows)
    refusals = sum(1 for r in rows if r[arm].get("refused"))
    incomplete = sum(1 for r in rows if r[arm].get("complete") is False)
    walls = [r[arm]["wall_s"] for r in rows if r[arm].get("wall_s") is not None]
    return {
        "cases": n,
        "hit_at_1": round(hit1 / n, 4),
        "hit_at_1_count": hit1,
        "hit_at_5": round(hit5 / n, 4),
        "hit_at_5_count": hit5,
        "mrr": round(mrr, 4),
        "refusal_count": refusals,
        "refusal_rate": round(refusals / n, 4),
        "incomplete_count": incomplete,
        "incomplete_rate": round(incomplete / n, 4),
        "median_wall_s": round(statistics.median(walls), 4) if walls else None,
    }


def evaluate_verdicts(blast_summary: dict, suspects_summary: dict) -> dict:
    impact = blast_summary.get("devmap_impact", {})
    blast = blast_summary.get("devmap_blast", {})
    dm_susp = suspects_summary.get("devmap_suspects", {})
    blame = suspects_summary.get("git_blame_recency", {})

    impact_recall = impact.get("micro_recall", 0.0)
    impact_wi = impact.get("walk_incomplete_rate", 0.0)
    blast_cf = blast.get("complete_false_rate", 0.0)

    blast_reasons: list[str] = []
    if impact_recall < BLAST_RECALL_THRESHOLD:
        blast_reasons.append(
            f"devmap impact micro recall {impact_recall:.1%} < {BLAST_RECALL_THRESHOLD:.0%} threshold"
        )
    if impact_wi > BLAST_INCOMPLETE_THRESHOLD:
        blast_reasons.append(
            f"devmap impact walk_incomplete rate {impact_wi:.1%} > {BLAST_INCOMPLETE_THRESHOLD:.0%} threshold"
        )
    if blast_cf > BLAST_INCOMPLETE_THRESHOLD:
        blast_reasons.append(
            f"devmap blast complete:false rate {blast_cf:.1%} > {BLAST_INCOMPLETE_THRESHOLD:.0%} threshold"
        )

    blast_verdict = "REFUTED" if blast_reasons else "PASSED"

    dm_hit5 = dm_susp.get("hit_at_5", 0.0)
    blame_hit5 = blame.get("hit_at_5", 0.0)
    suspects_reasons: list[str] = []
    if dm_hit5 <= blame_hit5:
        suspects_reasons.append(
            f"devmap suspects Hit@5 ({dm_hit5:.1%}) did not beat git blame recency Hit@5 ({blame_hit5:.1%})"
        )
    suspects_verdict = "REFUTED" if suspects_reasons else "PASSED"

    verdicts: dict = {
        "blast_radius": {
            "verdict": blast_verdict,
            "thresholds": {
                "min_recall": BLAST_RECALL_THRESHOLD,
                "max_incomplete_rate": BLAST_INCOMPLETE_THRESHOLD,
            },
            "reasons": blast_reasons,
        },
        "regression_suspects": {
            "verdict": suspects_verdict,
            "criterion": "devmap_suspects.hit_at_5 > git_blame_recency.hit_at_5",
            "reasons": suspects_reasons,
        },
    }

    impact_lsp = blast_summary.get("devmap_impact_lsp")
    blast_lsp = blast_summary.get("devmap_blast_lsp")
    if isinstance(impact_lsp, dict) and isinstance(blast_lsp, dict) and impact_lsp.get("cases", 0) > 0:
        lsp_recall = impact_lsp.get("micro_recall", 0.0)
        lsp_wi = impact_lsp.get("walk_incomplete_rate", 0.0)
        lsp_cf = blast_lsp.get("complete_false_rate", 0.0)
        lsp_reasons: list[str] = []
        if lsp_recall < BLAST_RECALL_THRESHOLD:
            lsp_reasons.append(
                f"devmap impact (--lsp) micro recall {lsp_recall:.1%} < {BLAST_RECALL_THRESHOLD:.0%} threshold"
            )
        if lsp_wi > BLAST_INCOMPLETE_THRESHOLD:
            lsp_reasons.append(
                f"devmap impact (--lsp) walk_incomplete rate {lsp_wi:.1%} > {BLAST_INCOMPLETE_THRESHOLD:.0%} threshold"
            )
        if lsp_cf > BLAST_INCOMPLETE_THRESHOLD:
            lsp_reasons.append(
                f"devmap blast (--lsp) complete:false rate {lsp_cf:.1%} > {BLAST_INCOMPLETE_THRESHOLD:.0%} threshold"
            )
        verdicts["blast_radius_lsp"] = {
            "verdict": "REFUTED" if lsp_reasons else "PASSED",
            "thresholds": {
                "min_recall": BLAST_RECALL_THRESHOLD,
                "max_incomplete_rate": BLAST_INCOMPLETE_THRESHOLD,
            },
            "reasons": lsp_reasons,
            "delta_vs_syntax": {
                "impact_micro_recall_delta": round(lsp_recall - impact_recall, 4),
                "impact_walk_incomplete_delta": round(lsp_wi - impact_wi, 4),
                "blast_micro_recall_delta": round(
                    blast_lsp.get("micro_recall", 0.0) - blast.get("micro_recall", 0.0), 4
                ),
                "blast_complete_false_delta": round(lsp_cf - blast_cf, 4),
            },
        }
    return verdicts


def run_rg_baseline(worktree: Path, symbol: str, def_file: str, extensions: list[str], rg_bin: str) -> dict:
    t0 = time.perf_counter()
    cmd = [rg_bin, "--files-with-matches", "--fixed-strings", "--word-regexp", symbol, "."]
    proc = run_cmd(cmd, cwd=worktree)
    wall = time.perf_counter() - t0
    files: set[str] = set()
    if proc.returncode == 0:
        for line in proc.stdout.splitlines():
            rel = line.strip().lstrip("./")
            if rel and rel != def_file and any(rel.endswith(ext) for ext in extensions):
                files.add(rel)
    return {"files": sorted(files), "wall_s": wall}


def run_devmap_impact(devmap_bin: Path, db: Path, worktree: Path, symbol: str, def_file: str) -> dict:
    t0 = time.perf_counter()
    # Try qualified def_file::symbol first if bare symbol is ambiguous or unavailable
    query = symbol
    proc = run_cmd(
        [str(devmap_bin), "--db", str(db), "--root", str(worktree), "--json", "--progress", "never", "impact", query],
    )
    data = {}
    if proc.returncode == 0 and proc.stdout.strip():
        try:
            data = json.loads(proc.stdout)
        except json.JSONDecodeError:
            data = {}
    res_status = data.get("resolution")
    if (proc.returncode != 0 or res_status != "Available") and def_file:
        proc2 = run_cmd(
            [str(devmap_bin), "--db", str(db), "--root", str(worktree), "--json", "--progress", "never",
             "impact", f"{def_file}::{symbol}"],
        )
        if proc2.returncode == 0 and proc2.stdout.strip():
            try:
                data2 = json.loads(proc2.stdout)
                if data2.get("resolution") == "Available":
                    data = data2
                    query = f"{def_file}::{symbol}"
            except json.JSONDecodeError:
                pass
    wall = time.perf_counter() - t0

    files: set[str] = set()
    for item in data.get("items") or []:
        sf = item.get("source_file")
        if sf and sf != def_file:
            files.add(sf)
    wi = bool(data.get("walk_incomplete"))
    unavail = data.get("resolution") != "Available"
    trunc = bool(data.get("truncated"))
    return {
        "query": query,
        "files": sorted(files),
        "items": len(data.get("items") or []),
        "walk_incomplete": wi,
        "walk_incomplete_reason": data.get("walk_incomplete"),
        "unavailable": unavail,
        "truncated": trunc,
        "wall_s": wall,
    }


def run_devmap_blast(devmap_bin: Path, db: Path, worktree: Path, parent_commit: str, def_file: str) -> dict:
    t0 = time.perf_counter()
    proc = run_cmd(
        [str(devmap_bin), "--db", str(db), "--root", str(worktree), "--json", "--progress", "never",
         "blast", "--since", parent_commit],
    )
    wall = time.perf_counter() - t0
    data = {}
    if proc.returncode == 0 and proc.stdout.strip():
        try:
            data = json.loads(proc.stdout)
        except json.JSONDecodeError:
            data = {}
    unavail_kinds = [u.get("kind", "") for u in (data.get("unavailable") or []) if isinstance(u, dict)]
    files: set[str] = set()
    for sym in data.get("impacted") or []:
        fp = sym.get("file_path")
        if fp and fp != def_file:
            files.add(fp)
    for fobj in data.get("files") or []:
        fp = fobj.get("path")
        if fp and fp != def_file and not fobj.get("changed", False):
            files.add(fp)
    complete = data.get("complete")
    walk_inc = any(k in ("impact_incomplete", "walk_incomplete", "affected_tests_incomplete") for k in unavail_kinds)
    return {
        "files": sorted(files),
        "complete": bool(complete) if complete is not None else False,
        "walk_incomplete": walk_inc,
        "seeds_capped": "seeds_capped" in unavail_kinds,
        "change_unattributed": "change_unattributed" in unavail_kinds or bool(data.get("unattributed")),
        "unavailable": sorted(set(unavail_kinds)),
        "seeds": len(data.get("seeds") or []),
        "wall_s": wall,
    }


def run_devmap_suspects(
    devmap_bin: Path,
    db: Path,
    worktree: Path,
    symptom_symbol: str,
    symptom_file: str,
    since_commit: str,
) -> dict:
    t0 = time.perf_counter()
    query = symptom_symbol
    proc = run_cmd(
        [str(devmap_bin), "--db", str(db), "--root", str(worktree), "--json", "--progress", "never",
         "suspects", query, "--since", since_commit],
    )
    data = {}
    if proc.returncode == 0 and proc.stdout.strip():
        try:
            data = json.loads(proc.stdout)
        except json.JSONDecodeError:
            data = {}
    unavail_kinds = [u.get("kind", "") for u in (data.get("unavailable") or []) if isinstance(u, dict)]
    if "symptom_not_found" in unavail_kinds and symptom_file:
        proc2 = run_cmd(
            [str(devmap_bin), "--db", str(db), "--root", str(worktree), "--json", "--progress", "never",
             "suspects", f"{symptom_file}::{symptom_symbol}", "--since", since_commit],
        )
        if proc2.returncode == 0 and proc2.stdout.strip():
            try:
                data2 = json.loads(proc2.stdout)
                u2 = [u.get("kind", "") for u in (data2.get("unavailable") or []) if isinstance(u, dict)]
                if "symptom_not_found" not in u2:
                    data = data2
                    unavail_kinds = u2
                    query = f"{symptom_file}::{symptom_symbol}"
            except json.JSONDecodeError:
                pass
    wall = time.perf_counter() - t0

    ranked = [s["commit"] for s in (data.get("suspects") or []) if "commit" in s]
    fatal_refusal = any(k in FATAL_SUSPECT_KINDS for k in unavail_kinds) or proc.returncode != 0
    return {
        "query": query,
        "ranked_commits": ranked,
        "complete": bool(data.get("complete", False)),
        "refused": fatal_refusal,
        "waylode_available": not fatal_refusal,
        "waylode_walk_incomplete": (not fatal_refusal) and bool(unavail_kinds),
        "unavailable": sorted(set(unavail_kinds)),
        "cone_size": int(data.get("cone_size", 0)),
        "blamed_symbols": int(data.get("blamed_symbols", 0)),
        "wall_s": wall,
    }


def run_git_blame_recency(worktree: Path, symptom_file: str, since_commit: str, until_commit: str) -> dict:
    """Rank commits that own lines in symptom_file at until_commit (restricted to since..until)
    by committer timestamp descending (most recent first).
    """
    t0 = time.perf_counter()
    rev_proc = run_cmd(["git", "-C", str(worktree), "rev-list", f"{since_commit}..{until_commit}"])
    in_window = set(rev_proc.stdout.splitlines())
    blame_proc = run_cmd(
        ["git", "-C", str(worktree), "blame", "--porcelain", until_commit, "--", symptom_file]
    )
    wall = time.perf_counter() - t0
    if blame_proc.returncode != 0:
        return {"ranked_commits": [], "refused": True, "complete": False, "wall_s": wall}

    commit_times: dict[str, int] = {}
    cur_sha: str | None = None
    for line in blame_proc.stdout.splitlines():
        parts = line.split()
        if len(parts) >= 3 and len(parts[0]) == 40 and all(c in "0123456789abcdef" for c in parts[0]):
            cur_sha = parts[0]
        elif cur_sha and line.startswith("committer-time "):
            try:
                ts = int(line.split()[1])
                if cur_sha in in_window:
                    commit_times[cur_sha] = max(commit_times.get(cur_sha, -1), ts)
            except ValueError:
                pass

    # Deterministic tie-break by SHA descending after timestamp descending
    ranked = [sha for sha, _ in sorted(commit_times.items(), key=lambda kv: (-kv[1], kv[0]))]
    return {
        "ranked_commits": ranked,
        "refused": False,
        "complete": True,
        "wall_s": wall,
    }


def render_report(summary: dict) -> str:
    prov = summary["provenance"]
    blast = summary["blast_radius"]
    susp = summary["regression_suspects"]
    verdicts = summary["verdicts"]

    lines: list[str] = [
        f"# Multi-Repo Blast-Radius & Regression-Suspects Accuracy Report ({summary['run_id']})",
        "",
        "## 1. Executive Verdicts",
        "",
        f"- **Blast-radius suite ({blast['cases']} breaking PRs across {len(prov['repositories'])} external repos):** **{verdicts['blast_radius']['verdict']}**",
    ]
    for r in verdicts["blast_radius"]["reasons"]:
        lines.append(f"  - Refutation trigger: {r}")
    if not verdicts["blast_radius"]["reasons"]:
        lines.append("  - Passed all stated thresholds (recall >= 80%, incomplete rate <= 50%).")

    has_lsp_build = "devmap_impact_lsp" in blast["overall"] and "devmap_blast_lsp" in blast["overall"]
    if has_lsp_build and "blast_radius_lsp" in verdicts:
        vlsp = verdicts["blast_radius_lsp"]
        lines.append(
            f"- **Blast-radius suite with `--lsp` ({blast['overall']['devmap_impact_lsp']['cases']} breaking PRs across {len(prov['repositories'])} external repos):** **{vlsp['verdict']}**"
        )
        for r in vlsp["reasons"]:
            lines.append(f"  - Refutation trigger: {r}")
        if not vlsp["reasons"]:
            lines.append("  - Passed all stated thresholds (recall >= 80%, incomplete rate <= 50%).")
        delta = vlsp.get("delta_vs_syntax") or {}
        if delta:
            lines.append(
                f"  - Delta vs syntax-only: `impact` recall `{delta.get('impact_micro_recall_delta', 0.0):+.1%}`, "
                f"`impact` `walk_incomplete` `{delta.get('impact_walk_incomplete_delta', 0.0):+.1%}`, "
                f"`blast` recall `{delta.get('blast_micro_recall_delta', 0.0):+.1%}`, "
                f"`blast` `complete:false` `{delta.get('blast_complete_false_delta', 0.0):+.1%}`."
            )

    lines.append(
        f"- **Regression-suspects suite ({susp['cases']} `git bisect`-verified regressions across {len(prov['repositories'])} external repos):** **{verdicts['regression_suspects']['verdict']}**"
    )
    for r in verdicts["regression_suspects"]["reasons"]:
        lines.append(f"  - Refutation trigger: {r}")
    if not verdicts["regression_suspects"]["reasons"]:
        lines.append("  - Passed: `devmap suspects` beat `git blame` recency on Hit@5.")

    lines.extend([
        "",
        "## 2. Blast-Radius Accuracy (DevMap vs `rg` and LSP)",
        "",
        "| Arm | Cases | Micro Precision | Micro Recall | Micro F1 | Macro Recall | `walk_incomplete` | `complete: false` | `seeds_capped` | `change_unattributed` | Median Wall (s) |",
        "|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|",
    ])
    blast_arm_rows = [
        ("`devmap impact`", "devmap_impact"),
        ("`devmap blast`", "devmap_blast"),
    ]
    if has_lsp_build:
        blast_arm_rows.extend([
            ("`devmap impact` (`--lsp`)", "devmap_impact_lsp"),
            ("`devmap blast` (`--lsp`)", "devmap_blast_lsp"),
        ])
    blast_arm_rows.extend([
        ("`rg` (literal)", "rg"),
        ("LSP (`references`)", "lsp"),
    ])
    for label, key in blast_arm_rows:
        m = blast["overall"][key]
        if m.get("cases", 0) == 0:
            continue
        wi = f"{m['walk_incomplete_rate']:.1%} ({m['walk_incomplete_count']})" if "walk_incomplete_rate" in m else "—"
        cf = f"{m['complete_false_rate']:.1%} ({m['complete_false_count']})" if "complete_false_rate" in m else "—"
        sc = f"{m['seeds_capped_rate']:.1%} ({m['seeds_capped_count']})" if "seeds_capped_rate" in m else "—"
        cu = f"{m['change_unattributed_rate']:.1%} ({m['change_unattributed_count']})" if "change_unattributed_rate" in m else "—"
        wall_str = f"{m['median_wall_s']:.3f}" if m.get("median_wall_s") is not None else "—"
        lines.append(
            f"| {label} | {m['cases']} | {m['micro_precision']:.1%} | {m['micro_recall']:.1%} | {m['micro_f1']:.1%} | "
            f"{m['macro_recall']:.1%} | {wi} | {cf} | {sc} | {cu} | {wall_str} |"
        )

    lines.extend([
        "",
        "### Per-Repository Blast-Radius Breakdown",
        "",
        "| Repo (Language) | Cases | `devmap impact` Recall / Prec | `devmap blast` Recall / `complete:false` | `rg` Recall / Prec | LSP Recall / Prec (ok%) |",
        "|---|---:|---|---|---|---|",
    ])
    for repo_meta in prov["repositories"]:
        rname = repo_meta["name"]
        rm = blast["by_repo"].get(rname, {})
        if not rm or rm.get("devmap_impact", {}).get("cases", 0) == 0:
            continue
        di = rm["devmap_impact"]
        db = rm["devmap_blast"]
        rgm = rm["rg"]
        lspm = rm["lsp"]
        lines.append(
            f"| `{repo_meta['repo']}` ({repo_meta['language']}) | {di['cases']} | "
            f"{di['micro_recall']:.1%} / {di['micro_precision']:.1%} | "
            f"{db['micro_recall']:.1%} / {db['complete_false_rate']:.1%} | "
            f"{rgm['micro_recall']:.1%} / {rgm['micro_precision']:.1%} | "
            f"{lspm['micro_recall']:.1%} / {lspm['micro_precision']:.1%} ({lspm['lsp_ok_rate']:.0%}) |"
        )

    if has_lsp_build:
        def _fmt_opt(val: float | int | None, fmt: str) -> str:
            return format(val, fmt) if val is not None else "—"

        lines.extend([
            "",
            "### Hybrid `--lsp` Build Comparison (Deltas, Coverage & Reuse Cache)",
            "",
            "| Repo (Language) | Cases | `impact --lsp` Recall / Prec (Δ Recall) | `blast --lsp` Recall / `complete:false` (Δ Recall) | Cold `lsp_ran` (did-not-run) | Warm `lsp_ran` (did-not-run) | Cold Edges Added (Total / Med) | Warm Reuse File Hits (Total / Med) |",
            "|---|---:|---|---|---|---|---|---|",
        ])
        for repo_meta in prov["repositories"]:
            rname = repo_meta["name"]
            rm = blast["by_repo"].get(rname, {})
            if not rm or rm.get("devmap_impact_lsp", {}).get("cases", 0) == 0:
                continue
            di = rm["devmap_impact"]
            db = rm["devmap_blast"]
            dil = rm["devmap_impact_lsp"]
            dbl = rm["devmap_blast_lsp"]
            d_imp = dil["micro_recall"] - di["micro_recall"]
            d_bl = dbl["micro_recall"] - db["micro_recall"]
            edges_str = (
                f"{dil['lsp_edges_added_total']} / {_fmt_opt(dil['lsp_edges_added_median'], '.1f')}"
                if dil.get("lsp_edges_added_total") is not None
                else "— (did not run)"
            )
            reuse_str = (
                f"{dbl['lsp_reused_files_total']} / {_fmt_opt(dbl['lsp_reused_files_median'], '.1f')}"
                if dbl.get("lsp_reused_files_total") is not None
                else "— (did not run)"
            )
            lines.append(
                f"| `{repo_meta['repo']}` ({repo_meta['language']}) | {dil['cases']} | "
                f"{dil['micro_recall']:.1%} / {dil['micro_precision']:.1%} ({d_imp:+.1%}) | "
                f"{dbl['micro_recall']:.1%} / {dbl['complete_false_rate']:.1%} ({d_bl:+.1%}) | "
                f"{dil['lsp_ran_rate']:.1%} ({dil['did_not_run_count']}) | "
                f"{dbl['lsp_ran_rate']:.1%} ({dbl['did_not_run_count']}) | "
                f"{edges_str} | {reuse_str} |"
            )

        lines.extend([
            "",
            "### Build Latency, Peak RSS & Server Accounting",
            "",
            "| Build Mode | Cases | Median Build Wall (s) | Max Build Wall (s) | Median Peak RSS (MiB) | Max Peak RSS (MiB) | `lsp_ran` | `did_not_run` |",
            "|---|---:|---:|---:|---:|---:|---:|---:|",
        ])
        for b_label, b_key in [
            ("Syntax-only parent (`--full`)", "devmap_impact"),
            ("Syntax-only commit (`--full`)", "devmap_blast"),
            ("Hybrid `--lsp` parent (cold `--full --lsp`)", "devmap_impact_lsp"),
            ("Hybrid `--lsp` commit (warm incremental `--lsp`)", "devmap_blast_lsp"),
        ]:
            bm = blast["overall"][b_key]
            if bm.get("cases", 0) == 0:
                continue
            lsp_ran_s = (
                f"{bm['lsp_ran_rate']:.1%} ({bm['lsp_ran_count']})"
                if "lsp_ran_rate" in bm
                else "—"
            )
            dnr_s = (
                f"{bm['did_not_run_rate']:.1%} ({bm['did_not_run_count']})"
                if "did_not_run_rate" in bm
                else "—"
            )
            lines.append(
                f"| {b_label} | {bm['cases']} | "
                f"{_fmt_opt(bm.get('build_median_wall_s'), '.3f')} | "
                f"{_fmt_opt(bm.get('build_max_wall_s'), '.3f')} | "
                f"{_fmt_opt(bm.get('build_peak_rss_mb_median'), '.1f')} | "
                f"{_fmt_opt(bm.get('build_peak_rss_mb_max'), '.1f')} | "
                f"{lsp_ran_s} | {dnr_s} |"
            )

        cold_dnr = blast["overall"]["devmap_impact_lsp"].get("did_not_run_reasons") or {}
        warm_dnr = blast["overall"]["devmap_blast_lsp"].get("did_not_run_reasons") or {}
        if cold_dnr or warm_dnr:
            lines.append("")
            lines.append("Did-not-run reasons:")
            if cold_dnr:
                lines.append(f"- Cold parent `--lsp`: {json.dumps(cold_dnr, sort_keys=True)}")
            if warm_dnr:
                lines.append(f"- Warm commit `--lsp`: {json.dumps(warm_dnr, sort_keys=True)}")

    lines.extend([
        "",
        "## 3. Regression-Suspects Accuracy (DevMap vs `git blame` Recency)",
        "",
        "Note: `waylode_codeintel_suspects` (`GitPulse/src-tauri/src/codeintel/suspects.rs`) invokes `dc_regress::suspects` through `dc_regress_store::StoreGraph` — the exact same analysis engine and store adapter as `devmap suspects` — and maps `SymptomNotFound` / `GitUnavailable` / `GraphEmpty` to `available: false` (fatal refusal) while surfacing non-fatal `unavailable` entries via `walk_incomplete`.",
        "",
        "| Arm | Cases | Hit@1 | Hit@5 | MRR | Refusal Rate | `complete: false` Rate | Median Wall (s) |",
        "|---|---:|---:|---:|---:|---:|---:|---:|",
    ])
    for label, key in [
        ("`devmap suspects` / `waylode_codeintel_suspects`", "devmap_suspects"),
        ("`git blame` recency (symptom file)", "git_blame_recency"),
    ]:
        m = susp["overall"][key]
        lines.append(
            f"| {label} | {m['cases']} | {m['hit_at_1']:.1%} ({m['hit_at_1_count']}/{m['cases']}) | "
            f"{m['hit_at_5']:.1%} ({m['hit_at_5_count']}/{m['cases']}) | {m['mrr']:.3f} | "
            f"{m['refusal_rate']:.1%} ({m['refusal_count']}) | {m['incomplete_rate']:.1%} ({m['incomplete_count']}) | "
            f"{m['median_wall_s']:.3f} |"
        )

    lines.extend([
        "",
        "### Per-Repository Suspects Breakdown",
        "",
        "| Repo (Language) | Cases | `devmap suspects` Hit@1 / Hit@5 / MRR (Refusal) | `git blame` Hit@1 / Hit@5 / MRR |",
        "|---|---:|---|---|",
    ])
    for repo_meta in prov["repositories"]:
        rname = repo_meta["name"]
        rm = susp["by_repo"].get(rname, {})
        if not rm or rm.get("devmap_suspects", {}).get("cases", 0) == 0:
            continue
        ds = rm["devmap_suspects"]
        gb = rm["git_blame_recency"]
        lines.append(
            f"| `{repo_meta['repo']}` ({repo_meta['language']}) | {ds['cases']} | "
            f"{ds['hit_at_1']:.1%} / {ds['hit_at_5']:.1%} / {ds['mrr']:.3f} ({ds['refusal_rate']:.1%}) | "
            f"{gb['hit_at_1']:.1%} / {gb['hit_at_5']:.1%} / {gb['mrr']:.3f} |"
        )

    lines.extend([
        "",
        "## 4. Provenance & Reproducibility",
        "",
        f"- **Run timestamp (UTC):** `{prov['timestamp_utc']}`",
        f"- **Repeats:** `{prov['repeats']}` (deterministic evaluation on clean frozen worktrees; offline env enforced)",
        f"- **Host 1m load range:** `[{prov['load_1m_range'][0]:.2f}, {prov['load_1m_range'][1]:.2f}]`",
        f"- **Owner repositories excluded:** `{', '.join(prov['excluded_owner_repos'])}`",
        "",
        "### Pinned External Corpus",
        "",
        "| Repository | Language | Pinned Commit | LSP Server |",
        "|---|---|---|---|",
    ])
    for r in prov["repositories"]:
        lines.append(f"| `{r['repo']}` | {r['language']} | `{r['pinned_commit']}` | `{r['lsp_server']}` |")

    lines.extend([
        "",
        "### Binary Digests (SHA-256)",
        "",
        "| Tool | Path | SHA-256 |",
        "|---|---|---|",
    ])
    for tool, info in sorted(prov["binaries"].items()):
        lines.append(f"| `{tool}` | `{info['path']}` | `{info['sha256']}` |")

    repro_extra = " \\\n  --include-lsp-build" if prov.get("include_lsp_build") else ""
    lines.extend([
        "",
        "### Reproducing",
        "",
        "```bash",
        "python3 benchmarks/accuracy/run_accuracy.py \\",
        "  --corpus benchmarks/accuracy/corpus.json \\",
        "  --repos-dir /tmp/accuracy-corpus \\",
        "  --devmap rust/target/release/devmap \\",
        f"  --cases-dir benchmarks/results/accuracy/{summary['run_id']} \\",
        f"  --out /tmp/accuracy-repro{repro_extra}",
        "```",
        "",
    ])
    return "\n".join(lines)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--corpus", type=Path, required=True)
    parser.add_argument("--repos-dir", type=Path, required=True)
    parser.add_argument("--devmap", type=Path, required=True)
    parser.add_argument("--cases-dir", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--run-id", default=None)
    parser.add_argument("--lsp-timeout", type=float, default=12.0)
    parser.add_argument("--include-lsp-build", action="store_true", default=False)
    parser.add_argument("--lsp-build-timeout", type=int, default=None)
    parser.add_argument("--lsp-memory-mb", type=int, default=None)
    parser.add_argument("--lsp-max-files", type=int, default=None)
    parser.add_argument("--limit-blast", type=int, default=0)
    parser.add_argument("--limit-suspects", type=int, default=0)
    args = parser.parse_args()

    corpus = json.loads(args.corpus.read_text())
    for repo_meta in corpus["repositories"]:
        if any(ex in repo_meta["repo"].lower() or ex == repo_meta["name"].lower() for ex in EXCLUDED_OWNER_REPOS):
            raise SystemExit(f"owner repository forbidden: {repo_meta['repo']}")

    devmap_bin = args.devmap.resolve()
    if not devmap_bin.is_file():
        raise SystemExit(f"devmap binary not found: {devmap_bin}")
    rg_bin = shutil.which("rg")
    if not rg_bin:
        raise SystemExit("rg binary not found on PATH")

    lsp_bins: dict[str, str] = {}
    for r in corpus["repositories"]:
        srv = r["lsp_server"]
        b = resolve_lsp_binary(srv)
        if not b:
            raise SystemExit(f"LSP binary not found: {srv}")
        lsp_bins[srv] = b

    binaries_prov = {
        "devmap": {"path": str(devmap_bin), "sha256": sha256_file(devmap_bin)},
        "rg": {"path": rg_bin, "sha256": sha256_file(Path(rg_bin))},
    }
    for srv, bpath in lsp_bins.items():
        binaries_prov[srv] = {"path": bpath, "sha256": sha256_file(Path(bpath))}

    blast_cases = json.loads((args.cases_dir / "blast_cases.json").read_text())
    suspects_cases = json.loads((args.cases_dir / "suspects_cases.json").read_text())
    if args.limit_blast > 0:
        blast_cases = blast_cases[: args.limit_blast]
    if args.limit_suspects > 0:
        suspects_cases = suspects_cases[: args.limit_suspects]

    repo_by_name = {r["name"]: r for r in corpus["repositories"]}
    out_dir = args.out.resolve()
    out_dir.mkdir(parents=True, exist_ok=True)
    run_id = args.run_id or out_dir.name

    loads: list[float] = [os.getloadavg()[0]]
    blast_rows: list[dict] = []
    suspects_rows: list[dict] = []

    scratch_root = Path(tempfile.mkdtemp(prefix="devmap-accuracy-"))
    try:
        # Create one clean detached worktree per repo under scratch_root
        worktrees: dict[str, Path] = {}
        for rname, rmeta in repo_by_name.items():
            repo_dir = (args.repos_dir / rname).resolve()
            wt = scratch_root / f"wt-{rname}"
            run_cmd(["git", "-C", str(repo_dir), "worktree", "add", "--detach", str(wt), rmeta["pinned_commit"]])
            worktrees[rname] = wt

        lsp_build_flags: list[str] = []
        if args.include_lsp_build:
            lsp_build_flags.append("--lsp")
            if args.lsp_build_timeout is not None:
                lsp_build_flags.extend(["--lsp-timeout", str(args.lsp_build_timeout)])
            if args.lsp_memory_mb is not None:
                lsp_build_flags.extend(["--lsp-memory-mb", str(args.lsp_memory_mb)])
            if args.lsp_max_files is not None:
                lsp_build_flags.extend(["--lsp-max-files", str(args.lsp_max_files)])
        lsp_build_proc_timeout = float((args.lsp_build_timeout or 90) + 120)

        def eval_repo(rname: str) -> tuple[list[dict], list[dict], list[float]]:
            rmeta = repo_by_name[rname]
            wt = worktrees[rname]
            r_blast = [c for c in blast_cases if c["repo"] == rname]
            r_susp = [c for c in suspects_cases if c["repo"] == rname]
            local_blast: list[dict] = []
            local_susp: list[dict] = []
            local_loads: list[float] = []
            db_parent = scratch_root / f"db-{rname}-parent.sqlite"
            db_commit = scratch_root / f"db-{rname}-commit.sqlite"
            db_until = scratch_root / f"db-{rname}-until.sqlite"
            state_syntax = scratch_root / f"state-{rname}-syntax"
            db_parent_lsp = scratch_root / f"db-{rname}-parent-lsp.sqlite"
            db_commit_lsp = scratch_root / f"db-{rname}-commit-lsp.sqlite"
            state_parent_lsp = scratch_root / f"state-{rname}-parent-lsp"
            state_commit_lsp = scratch_root / f"state-{rname}-commit-lsp"

            for idx, case in enumerate(r_blast, start=1):
                gt = set(case["ground_truth_caller_files"])
                local_loads.append(os.getloadavg()[0])

                ensure_clean_checkout(wt, case["parent_commit"])
                remove_sqlite_store(db_parent)
                if state_syntax.exists():
                    shutil.rmtree(state_syntax)
                build_p = run_cmd_measured(
                    [str(devmap_bin), "--db", str(db_parent), "--progress", "never", "build", "--full", str(wt)],
                    timeout=120.0,
                    extra_env={"DEVMAP_HOME": str(state_syntax)},
                )
                if build_p["returncode"] != 0:
                    raise RuntimeError(f"devmap build failed on {case['case_id']} parent: {build_p['stderr'][-500:]}")

                dm_imp = run_devmap_impact(devmap_bin, db_parent, wt, case["symbol"], case["def_file"])
                dm_imp["build_wall_s"] = round(build_p["wall_s"], 4)
                dm_imp["build_peak_rss_mb"] = build_p["peak_rss_mb"]

                dm_imp_lsp: dict | None = None
                if args.include_lsp_build:
                    remove_sqlite_store(db_parent_lsp)
                    if state_parent_lsp.exists():
                        shutil.rmtree(state_parent_lsp)
                    build_p_lsp = run_cmd_measured(
                        [
                            str(devmap_bin),
                            "--db",
                            str(db_parent_lsp),
                            "--json",
                            "--progress",
                            "never",
                            "build",
                            "--full",
                            *lsp_build_flags,
                            str(wt),
                        ],
                        timeout=lsp_build_proc_timeout,
                        extra_env={"DEVMAP_HOME": str(state_parent_lsp)},
                    )
                    lsp_meta_p = parse_lsp_build_report(build_p_lsp, expected_server=rmeta["lsp_server"])
                    if build_p_lsp["returncode"] == 0 and not build_p_lsp["timed_out"]:
                        dm_imp_lsp = run_devmap_impact(
                            devmap_bin, db_parent_lsp, wt, case["symbol"], case["def_file"]
                        )
                    else:
                        dm_imp_lsp = {
                            "query": case["symbol"],
                            "files": [],
                            "items": 0,
                            "walk_incomplete": True,
                            "walk_incomplete_reason": "lsp_build_failed",
                            "unavailable": True,
                            "truncated": False,
                            "wall_s": 0.0,
                        }
                    dm_imp_lsp.update(lsp_meta_p)
                    dm_imp_lsp["build_wall_s"] = round(build_p_lsp["wall_s"], 4)
                    dm_imp_lsp["build_peak_rss_mb"] = build_p_lsp["peak_rss_mb"]
                    if build_p_lsp["returncode"] == 0 and not build_p_lsp["timed_out"]:
                        copy_sqlite_and_state(db_parent_lsp, db_commit_lsp, state_parent_lsp, state_commit_lsp)
                    else:
                        remove_sqlite_store(db_commit_lsp)
                        if state_commit_lsp.exists():
                            shutil.rmtree(state_commit_lsp)

                rg_res = run_rg_baseline(wt, case["symbol"], case["def_file"], rmeta["extensions"], rg_bin)
                lsp_res = query_lsp_references(
                    wt,
                    case["def_file"],
                    case["def_line"],
                    case["def_col"],
                    rmeta["language"],
                    rmeta["lsp_server"],
                    lsp_bins[rmeta["lsp_server"]],
                    timeout_s=args.lsp_timeout,
                )
                lsp_files = {f for f in lsp_res["files"] if f != case["def_file"]}

                ensure_clean_checkout(wt, case["commit"])
                remove_sqlite_store(db_commit)
                if state_syntax.exists():
                    shutil.rmtree(state_syntax)
                build_c = run_cmd_measured(
                    [str(devmap_bin), "--db", str(db_commit), "--progress", "never", "build", "--full", str(wt)],
                    timeout=120.0,
                    extra_env={"DEVMAP_HOME": str(state_syntax)},
                )
                if build_c["returncode"] != 0:
                    raise RuntimeError(f"devmap build failed on {case['case_id']} commit: {build_c['stderr'][-500:]}")
                dm_blast = run_devmap_blast(devmap_bin, db_commit, wt, case["parent_commit"], case["def_file"])
                dm_blast["build_wall_s"] = round(build_c["wall_s"], 4)
                dm_blast["build_peak_rss_mb"] = build_c["peak_rss_mb"]

                dm_blast_lsp: dict | None = None
                if args.include_lsp_build:
                    build_c_lsp = run_cmd_measured(
                        [
                            str(devmap_bin),
                            "--db",
                            str(db_commit_lsp),
                            "--json",
                            "--progress",
                            "never",
                            "build",
                            *lsp_build_flags,
                            str(wt),
                        ],
                        timeout=lsp_build_proc_timeout,
                        extra_env={"DEVMAP_HOME": str(state_commit_lsp)},
                    )
                    lsp_meta_c = parse_lsp_build_report(build_c_lsp, expected_server=rmeta["lsp_server"])
                    if build_c_lsp["returncode"] == 0 and not build_c_lsp["timed_out"]:
                        dm_blast_lsp = run_devmap_blast(
                            devmap_bin, db_commit_lsp, wt, case["parent_commit"], case["def_file"]
                        )
                    else:
                        dm_blast_lsp = {
                            "files": [],
                            "complete": False,
                            "walk_incomplete": True,
                            "seeds_capped": False,
                            "change_unattributed": False,
                            "unavailable": ["lsp_build_failed"],
                            "seeds": 0,
                            "wall_s": 0.0,
                        }
                    dm_blast_lsp.update(lsp_meta_c)
                    dm_blast_lsp["build_wall_s"] = round(build_c_lsp["wall_s"], 4)
                    dm_blast_lsp["build_peak_rss_mb"] = build_c_lsp["peak_rss_mb"]

                row = {
                    "suite": "blast_radius",
                    "case_id": case["case_id"],
                    "repo": rname,
                    "language": rmeta["language"],
                    "commit": case["commit"],
                    "parent_commit": case["parent_commit"],
                    "symbol": case["symbol"],
                    "def_file": case["def_file"],
                    "ground_truth_count": len(gt),
                    "devmap_impact": {**compute_prf(set(dm_imp["files"]), gt), **dm_imp},
                    "devmap_blast": {**compute_prf(set(dm_blast["files"]), gt), **dm_blast},
                    "rg": {**compute_prf(set(rg_res["files"]), gt), **rg_res},
                    "lsp": {**compute_prf(lsp_files, gt), "ok": lsp_res["ok"], "error": lsp_res["error"],
                            "files": sorted(lsp_files), "wall_s": lsp_res["wall_s"]},
                }
                if args.include_lsp_build and dm_imp_lsp is not None and dm_blast_lsp is not None:
                    row["devmap_impact_lsp"] = {**compute_prf(set(dm_imp_lsp["files"]), gt), **dm_imp_lsp}
                    row["devmap_blast_lsp"] = {**compute_prf(set(dm_blast_lsp["files"]), gt), **dm_blast_lsp}
                local_blast.append(row)
                if idx % 10 == 0 or idx == len(r_blast):
                    print(f"[{rname} blast] {idx}/{len(r_blast)} completed", file=sys.stderr, flush=True)

            for idx, case in enumerate(r_susp, start=1):
                local_loads.append(os.getloadavg()[0])
                ensure_clean_checkout(wt, case["until_commit"])
                db_until.unlink(missing_ok=True)
                build_u = run_cmd([str(devmap_bin), "--db", str(db_until), "--progress", "never", "build", "--full", str(wt)])
                if build_u.returncode != 0:
                    raise RuntimeError(f"devmap build failed on {case['case_id']}: {build_u.stderr[-500:]}")

                dm_susp = run_devmap_suspects(
                    devmap_bin, db_until, wt, case["symptom_symbol"], case["symptom_file"], case["since_commit"]
                )
                blame_res = run_git_blame_recency(wt, case["symptom_file"], case["since_commit"], case["until_commit"])
                dm_rank = compute_rank_metrics(dm_susp["ranked_commits"], case["culprit_commit"])
                bl_rank = compute_rank_metrics(blame_res["ranked_commits"], case["culprit_commit"])

                local_susp.append({
                    "suite": "regression_suspects",
                    "case_id": case["case_id"],
                    "repo": rname,
                    "language": rmeta["language"],
                    "until_commit": case["until_commit"],
                    "since_commit": case["since_commit"],
                    "culprit_commit": case["culprit_commit"],
                    "symptom_symbol": case["symptom_symbol"],
                    "symptom_file": case["symptom_file"],
                    "devmap_suspects": {
                        **dm_rank,
                        "query": dm_susp["query"],
                        "complete": dm_susp["complete"],
                        "refused": dm_susp["refused"],
                        "waylode_available": dm_susp["waylode_available"],
                        "waylode_walk_incomplete": dm_susp["waylode_walk_incomplete"],
                        "unavailable": dm_susp["unavailable"],
                        "cone_size": dm_susp["cone_size"],
                        "blamed_symbols": dm_susp["blamed_symbols"],
                        "wall_s": dm_susp["wall_s"],
                    },
                    "git_blame_recency": {
                        **bl_rank,
                        "complete": blame_res["complete"],
                        "refused": blame_res["refused"],
                        "wall_s": blame_res["wall_s"],
                    },
                })
                if idx % 10 == 0 or idx == len(r_susp):
                    print(f"[{rname} suspects] {idx}/{len(r_susp)} completed", file=sys.stderr, flush=True)

            return local_blast, local_susp, local_loads

        with ThreadPoolExecutor(max_workers=max(1, len(repo_by_name))) as pool:
            futures = [pool.submit(eval_repo, rname) for rname in sorted(repo_by_name)]
            for fut in futures:
                lb, ls, ll = fut.result()
                blast_rows.extend(lb)
                suspects_rows.extend(ls)
                loads.extend(ll)
        blast_rows.sort(key=lambda r: r["case_id"])
        suspects_rows.sort(key=lambda r: r["case_id"])

        # Clean up worktrees cleanly
        for rname, wt in worktrees.items():
            repo_dir = (args.repos_dir / rname).resolve()
            run_cmd(["git", "-C", str(repo_dir), "worktree", "remove", "--force", str(wt)])
    finally:
        shutil.rmtree(scratch_root, ignore_errors=True)

    # Verify all provisioned binary hashes did not change during run
    for tool_name, info in binaries_prov.items():
        if sha256_file(Path(info["path"])) != info["sha256"]:
            raise SystemExit(f"{tool_name} binary changed during benchmark; results invalid")

    blast_arms = (
        ("devmap_impact", "devmap_blast", "devmap_impact_lsp", "devmap_blast_lsp", "rg", "lsp")
        if args.include_lsp_build
        else ("devmap_impact", "devmap_blast", "rg", "lsp")
    )
    blast_overall = {
        arm: aggregate_blast_arm(blast_rows, arm)
        for arm in blast_arms
    }
    blast_by_repo = {
        rname: {
            arm: aggregate_blast_arm([r for r in blast_rows if r["repo"] == rname], arm)
            for arm in blast_arms
        }
        for rname in repo_by_name
    }
    suspects_overall = {
        arm: aggregate_suspects_arm(suspects_rows, arm)
        for arm in ("devmap_suspects", "git_blame_recency")
    }
    suspects_by_repo = {
        rname: {
            arm: aggregate_suspects_arm([r for r in suspects_rows if r["repo"] == rname], arm)
            for arm in ("devmap_suspects", "git_blame_recency")
        }
        for rname in repo_by_name
    }

    verdicts = evaluate_verdicts(blast_overall, suspects_overall)

    summary = {
        "schema_version": 1,
        "run_id": run_id,
        "provenance": {
            "timestamp_utc": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
            "repeats": 1,
            "offline_measurement": True,
            "include_lsp_build": args.include_lsp_build,
            "lsp_build_config": (
                {
                    "lsp_timeout_s": args.lsp_build_timeout if args.lsp_build_timeout is not None else 90,
                    "lsp_memory_mb": args.lsp_memory_mb if args.lsp_memory_mb is not None else 2048,
                    "lsp_max_files": args.lsp_max_files if args.lsp_max_files is not None else 256,
                }
                if args.include_lsp_build
                else None
            ),
            "excluded_owner_repos": sorted(EXCLUDED_OWNER_REPOS),
            "binaries": binaries_prov,
            "repositories": corpus["repositories"],
            "corpus_scale": {
                "blast_cases": len(blast_rows),
                "suspects_cases": len(suspects_rows),
                "by_repo": {
                    rname: {
                        "blast_cases": sum(1 for r in blast_rows if r["repo"] == rname),
                        "suspects_cases": sum(1 for r in suspects_rows if r["repo"] == rname),
                    }
                    for rname in repo_by_name
                },
            },
            "load_1m_range": [round(min(loads), 3), round(max(loads), 3)],
        },
        "blast_radius": {
            "cases": len(blast_rows),
            "overall": blast_overall,
            "by_repo": blast_by_repo,
        },
        "regression_suspects": {
            "cases": len(suspects_rows),
            "overall": suspects_overall,
            "by_repo": suspects_by_repo,
        },
        "verdicts": verdicts,
    }

    # Write outputs
    (out_dir / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")
    with (out_dir / "measurements.jsonl").open("w", encoding="utf-8") as fh:
        for row in blast_rows + suspects_rows:
            fh.write(json.dumps(row, sort_keys=True) + "\n")
    (out_dir / "REPORT.md").write_text(render_report(summary))
    # Pin corpus & case manifests inside run folder
    shutil.copy2(args.corpus, out_dir / "corpus.json")
    if (args.cases_dir / "blast_cases.json").resolve() != (out_dir / "blast_cases.json").resolve():
        shutil.copy2(args.cases_dir / "blast_cases.json", out_dir / "blast_cases.json")
    if (args.cases_dir / "suspects_cases.json").resolve() != (out_dir / "suspects_cases.json").resolve():
        shutil.copy2(args.cases_dir / "suspects_cases.json", out_dir / "suspects_cases.json")

    print(json.dumps(verdicts, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
