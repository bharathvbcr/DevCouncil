#!/usr/bin/env python3
"""Interleaved A/B benchmark for schema v46 indexed k-hop SQLite edge queries.

Measures cold one-shot CLI queries (`--no-daemon --no-freshness-walk --json`)
for `ask`, `explore`, and `impact`, plus build-time and DB-size overhead via
`benchmarks/devmap_build_ab.sh`, across one or more corpora (typically
`DevCouncil` and `GitPulse`).

Reported metrics per corpus:
  - corpus size (tracked source bytes, indexed symbols, indexed edges)
  - file count (git ls-files)
  - min-of-N latency with spread (min / median / max ms)
  - measurement noise floor (same-binary interleaved A/A delta)
  - peak RSS (MiB, per-child `os.wait4` `ru_maxrss`)
  - index bytes added (SQLite DB byte delta and `dbstat` B-tree bytes if present)
  - build time delta (`cold`, `inc1`, `inc2` from `benchmarks/devmap_build_ab.sh`)
  - exact JSON parity check between baseline and candidate responses
"""

from __future__ import annotations

import argparse
import json
import os
import resource
import shutil
import sqlite3
import statistics
import subprocess
import sys
import time
from pathlib import Path
from typing import Any


REPO_ROOT = Path(__file__).resolve().parent.parent
BUILD_AB_SH = REPO_ROOT / "benchmarks" / "devmap_build_ab.sh"

# Default representative queries per corpus name (case-insensitive fallback).
DEFAULT_QUERIES: dict[str, dict[str, list[str]]] = {
    "devcouncil": {
        "ask": ["ask", "how does edge snapshot decoding work"],
        "explore": ["explore", "StoreQueryEngine"],
        "impact": ["impact", "generation_edges"],
    },
    "gitpulse": {
        "ask": ["ask", "how are pull requests synced and scored"],
        "explore": ["explore", "sync"],
        "impact": ["impact", "sync"],
    },
}


def run_timed_rss(cmd: list[str], cwd: Path) -> tuple[float, float, bytes, bytes, int]:
    """Run `cmd` in a child process and return (wall_ms, peak_rss_mib, stdout, stderr, rc).

    Uses `os.fork` + `os.execv` + `os.wait4` so `ru_maxrss` is measured strictly
    for the individual child process rather than accumulated across children.
    """
    out_r, out_w = os.pipe()
    err_r, err_w = os.pipe()
    start = time.perf_counter()
    pid = os.fork()
    if pid == 0:
        try:
            os.chdir(cwd)
            os.dup2(out_w, 1)
            os.dup2(err_w, 2)
            os.close(out_r)
            os.close(out_w)
            os.close(err_r)
            os.close(err_w)
            os.execv(cmd[0], cmd)
        except BaseException as exc:  # pragma: no cover
            os.write(2, f"exec failed: {exc}\n".encode())
            os._exit(127)
    os.close(out_w)
    os.close(err_w)

    # Read stdout/stderr via poll so large JSON payloads never deadlock the pipe.
    import select

    out_chunks: list[bytes] = []
    err_chunks: list[bytes] = []
    open_fds = {out_r: out_chunks, err_r: err_chunks}
    while open_fds:
        readable, _, _ = select.select(list(open_fds.keys()), [], [])
        for fd in readable:
            chunk = os.read(fd, 65536)
            if not chunk:
                os.close(fd)
                del open_fds[fd]
            else:
                open_fds[fd].append(chunk)

    _, status, rusage = os.wait4(pid, 0)
    elapsed_ms = (time.perf_counter() - start) * 1000.0
    rc = os.waitstatus_to_exitcode(status)
    # Linux reports ru_maxrss in KiB; macOS reports bytes.
    rss_bytes = rusage.ru_maxrss * 1024 if sys.platform != "darwin" else rusage.ru_maxrss
    peak_rss_mib = rss_bytes / (1024.0 * 1024.0)
    return elapsed_ms, peak_rss_mib, b"".join(out_chunks), b"".join(err_chunks), rc


def corpus_stats(corpus_dir: Path) -> dict[str, Any]:
    files_out = subprocess.check_output(
        ["git", "-C", str(corpus_dir), "ls-files", "-z"], text=False
    )
    rel_paths = [p.decode("utf-8", errors="replace") for p in files_out.split(b"\0") if p]
    total_bytes = 0
    for rel in rel_paths:
        p = corpus_dir / rel
        if p.is_file():
            try:
                total_bytes += p.stat().st_size
            except OSError:
                pass
    return {
        "file_count": len(rel_paths),
        "source_bytes": total_bytes,
    }


def inspect_index_bytes(db_path: Path) -> dict[str, Any]:
    """Query SQLite dbstat (if compiled in) for the exact B-tree size of the two v46 indexes."""
    total_db_bytes = sum(
        (db_path.parent / (db_path.name + ext)).stat().st_size
        for ext in ("", "-wal")
        if (db_path.parent / (db_path.name + ext)).exists()
    )
    result: dict[str, Any] = {"db_bytes": total_db_bytes, "dbstat": None}
    conn = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True)
    try:
        rows = conn.execute(
            "SELECT name, SUM(pgsize) FROM dbstat "
            "WHERE name IN ('idx_edge_rows_source_symbol', 'idx_edge_rows_target_symbol') "
            "GROUP BY name ORDER BY name"
        ).fetchall()
        result["dbstat"] = {name: int(sz) for name, sz in rows}
    except sqlite3.OperationalError:
        result["dbstat"] = None
    finally:
        conn.close()
    return result


def pick_queries(corpus_name: str, db_path: Path, candidate_bin: str) -> dict[str, list[str]]:
    """Return ask/explore/impact CLI subcommand args for the corpus.

    For impact, if the default symbol has no indexed match, automatically pick a
    real well-connected symbol from the corpus DB so the benchmark measures a
    genuine multi-hop traversal rather than a miss fallback.
    """
    base = DEFAULT_QUERIES.get(
        corpus_name.lower(),
        {
            "ask": ["ask", "main entry point"],
            "explore": ["explore", "main"],
            "impact": ["impact", "main"],
        },
    )
    queries = {k: list(v) for k, v in base.items()}

    # Pick a high-fan-in deterministic symbol for `impact` if default is generic.
    conn = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True)
    try:
        row = conn.execute(
            """
            SELECT target_symbol, COUNT(*) AS deg
            FROM edge_rows
            WHERE valid_to IS NULL
              AND edge_kind = 'Calls'
              AND confidence >= 0.8
              AND target_symbol LIKE '%::%'
            GROUP BY target_symbol
            HAVING deg BETWEEN 5 AND 50
            ORDER BY deg DESC, target_symbol ASC
            LIMIT 1
            """
        ).fetchone()
        if row:
            sym = row[0]
            queries["impact"] = ["impact", sym]
            # Also pick a clean bare name for `explore` from the same symbol.
            leaf = sym.split("::")[-1].split(".")[-1]
            if leaf and len(leaf) >= 4:
                queries["explore"] = ["explore", leaf]
    finally:
        conn.close()
    return queries


def parse_build_runs(tsv_path: Path) -> dict[tuple[str, str], dict[str, Any]]:
    rows: dict[tuple[str, str], list[dict[str, float]]] = {}
    with tsv_path.open() as f:
        header = f.readline().strip().split("\t")
        for line in f:
            parts = line.rstrip("\n").split("\t")
            if len(parts) < len(header):
                continue
            rec = dict(zip(header, parts))
            key = (rec["arm"], rec["kind"])
            rows.setdefault(key, []).append(
                {
                    "total": float(rec["total"]),
                    "persist": float(rec["persist"]) if rec["persist"] else 0.0,
                    "write": float(rec["write"]) if rec["write"] else 0.0,
                    "symbols": int(rec["symbols"]),
                    "edges": int(rec["edges"]),
                    "db_bytes": int(rec["db_bytes"]),
                }
            )
    summary: dict[tuple[str, str], dict[str, Any]] = {}
    for key, items in rows.items():
        totals = [x["total"] for x in items]
        summary[key] = {
            "min_s": min(totals),
            "median_s": statistics.median(totals),
            "max_s": max(totals),
            "persist_min_s": min(x["persist"] for x in items),
            "symbols": items[0]["symbols"],
            "edges": items[0]["edges"],
            "db_bytes": items[-1]["db_bytes"],
        }
    return summary


def summarize_samples(latencies: list[float], rsses: list[float]) -> dict[str, float]:
    return {
        "min_ms": min(latencies),
        "median_ms": statistics.median(latencies),
        "max_ms": max(latencies),
        "spread_ms": max(latencies) - min(latencies),
        "rss_min_mib": min(rsses),
        "rss_median_mib": statistics.median(rsses),
        "rss_max_mib": max(rsses),
    }


def bench_queries(
    corpus_dir: Path,
    baseline_bin: str,
    candidate_bin: str,
    base_db: Path,
    cand_db: Path,
    queries: dict[str, list[str]],
    reps: int,
) -> tuple[dict[str, Any], dict[str, Any]]:
    results: dict[str, Any] = {}
    noise_floor: dict[str, Any] = {}

    for label, subcmd in queries.items():
        base_cmd = [
            baseline_bin,
            *subcmd,
            "--db",
            str(base_db),
            "--no-daemon",
            "--no-freshness-walk",
            "--json",
        ]
        cand_cmd = [
            candidate_bin,
            *subcmd,
            "--db",
            str(cand_db),
            "--no-daemon",
            "--no-freshness-walk",
            "--json",
        ]

        # Warm OS page cache once per arm before timed reps.
        for warm_cmd in (base_cmd, cand_cmd):
            _, _, _, err, rc = run_timed_rss(warm_cmd, corpus_dir)
            if rc != 0:
                raise RuntimeError(f"Warmup failed ({rc}) for {warm_cmd}: {err.decode(errors='replace')}")

        base_lat: list[float] = []
        base_rss: list[float] = []
        cand_lat: list[float] = []
        cand_rss: list[float] = []
        base_json_sample: Any = None
        cand_json_sample: Any = None

        # Interleaved AB / BA order to cancel thermal/scheduling drift.
        for rep in range(reps):
            order = [("baseline", base_cmd), ("candidate", cand_cmd)]
            if rep % 2 == 1:
                order.reverse()
            for arm, cmd in order:
                ms, rss, out, err, rc = run_timed_rss(cmd, corpus_dir)
                if rc != 0:
                    raise RuntimeError(
                        f"Query failed ({arm} {label} rep={rep} rc={rc}): {err.decode(errors='replace')}"
                    )
                if arm == "baseline":
                    base_lat.append(ms)
                    base_rss.append(rss)
                    if base_json_sample is None:
                        base_json_sample = json.loads(out)
                else:
                    cand_lat.append(ms)
                    cand_rss.append(rss)
                    if cand_json_sample is None:
                        cand_json_sample = json.loads(out)

        # Strip the DB file path (`repository.store`) which differs only because
        # baseline and candidate read their own scratch SQLite files.
        def normalize_for_parity(obj: Any) -> Any:
            if isinstance(obj, dict):
                copy = dict(obj)
                if isinstance(copy.get("repository"), dict):
                    repo_copy = dict(copy["repository"])
                    repo_copy.pop("store", None)
                    copy["repository"] = repo_copy
                return copy
            return obj

        parity_ok = normalize_for_parity(base_json_sample) == normalize_for_parity(cand_json_sample)

        results[label] = {
            "query": " ".join(subcmd),
            "parity_exact": parity_ok,
            "baseline": summarize_samples(base_lat, base_rss),
            "candidate": summarize_samples(cand_lat, cand_rss),
        }

        # Same-binary A/A noise floor on candidate.
        aa_a: list[float] = []
        aa_b: list[float] = []
        for rep in range(max(3, reps)):
            ms1, _, _, _, rc1 = run_timed_rss(cand_cmd, corpus_dir)
            ms2, _, _, _, rc2 = run_timed_rss(cand_cmd, corpus_dir)
            if rc1 != 0 or rc2 != 0:
                raise RuntimeError(f"Noise floor run failed for {label}")
            if rep % 2 == 0:
                aa_a.append(ms1)
                aa_b.append(ms2)
            else:
                aa_b.append(ms1)
                aa_a.append(ms2)
        min_a = min(aa_a)
        min_b = min(aa_b)
        noise_floor[label] = {
            "a_min_ms": min_a,
            "b_min_ms": min_b,
            "abs_delta_ms": abs(min_a - min_b),
            "pct_delta": (abs(min_a - min_b) / max(min(min_a, min_b), 0.001)) * 100.0,
        }

    return results, noise_floor


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline", required=True, help="Path to baseline (v45) devmap binary")
    parser.add_argument("--candidate", required=True, help="Path to candidate (v46) devmap binary")
    parser.add_argument(
        "--corpus",
        action="append",
        required=True,
        help="Corpus spec as name=/path/to/repo (repeatable)",
    )
    parser.add_argument("--reps", type=int, default=5, help="Interleaved query reps per arm (default: 5)")
    parser.add_argument("--build-reps", type=int, default=1, help="Reps passed to devmap_build_ab.sh (default: 1)")
    parser.add_argument(
        "--reuse-build-ab",
        default=None,
        help="Optional directory with existing <corpus>/build_ab/runs.tsv to skip re-running devmap_build_ab.sh",
    )
    parser.add_argument("--out", default="/tmp/cold_khop_edges_ab", help="Output directory for scratch DBs and JSON")
    args = parser.parse_args()

    out_root = Path(args.out).resolve()
    out_root.mkdir(parents=True, exist_ok=True)

    full_report: dict[str, Any] = {
        "reps": args.reps,
        "build_reps": args.build_reps,
        "corpora": {},
    }

    for spec in args.corpus:
        name, raw_path = spec.split("=", 1)
        corpus_dir = Path(raw_path).resolve()
        corpus_out = out_root / name
        corpus_out.mkdir(parents=True, exist_ok=True)
        build_out = corpus_out / "build_ab"

        print(f"\n=== Corpus: {name} ({corpus_dir}) ===", flush=True)
        meta = corpus_stats(corpus_dir)

        # 1. Build comparison via benchmarks/devmap_build_ab.sh
        reused_tsv = (
            Path(args.reuse_build_ab).resolve() / name / "build_ab" / "runs.tsv"
            if args.reuse_build_ab
            else None
        )
        if reused_tsv and reused_tsv.is_file():
            print(f"Reusing build A/B results from {reused_tsv}", flush=True)
            tsv_path = reused_tsv
        else:
            if build_out.exists():
                shutil.rmtree(build_out)
            build_out.mkdir(parents=True)
            build_cmd = [
                "bash",
                str(BUILD_AB_SH),
                str(build_out),
                str(corpus_dir),
                str(args.build_reps),
                f"baseline={args.baseline}",
                f"candidate={args.candidate}",
            ]
            print(f"Running build A/B: {' '.join(build_cmd)}", flush=True)
            subprocess.run(build_cmd, check=True)
            tsv_path = build_out / "runs.tsv"
        build_summary = parse_build_runs(tsv_path)

        # 2. Build dedicated query DBs (devmap_build_ab.sh deletes its scratch DBs).
        base_db = corpus_out / "baseline-query.sqlite"
        cand_db = corpus_out / "candidate-query.sqlite"
        for arm_label, bin_path, db_path in [
            ("baseline", args.baseline, base_db),
            ("candidate", args.candidate, cand_db),
        ]:
            if not db_path.exists():
                print(f"Building dedicated {arm_label} query DB at {db_path}...", flush=True)
                subprocess.run(
                    [
                        bin_path,
                        "build",
                        str(corpus_dir),
                        "--db",
                        str(db_path),
                        "--full",
                        "--json",
                        "--progress",
                        "never",
                    ],
                    stdout=subprocess.DEVNULL,
                    check=True,
                )

        base_idx_info = inspect_index_bytes(base_db)
        cand_idx_info = inspect_index_bytes(cand_db)

        queries = pick_queries(name, cand_db, args.candidate)
        print(f"Benchmark queries for {name}: {queries}", flush=True)
        query_results, noise_floor = bench_queries(
            corpus_dir,
            args.baseline,
            args.candidate,
            base_db,
            cand_db,
            queries,
            args.reps,
        )

        cold_base = build_summary.get(("baseline", "cold"), {})
        cold_cand = build_summary.get(("candidate", "cold"), {})
        inc1_base = build_summary.get(("baseline", "inc1"), {})
        inc1_cand = build_summary.get(("candidate", "inc1"), {})
        inc2_base = build_summary.get(("baseline", "inc2"), {})
        inc2_cand = build_summary.get(("candidate", "inc2"), {})

        corpus_report = {
            "meta": {
                **meta,
                "symbols": cold_cand.get("symbols"),
                "edges": cold_cand.get("edges"),
            },
            "build": {
                "cold": {
                    "baseline_s": cold_base.get("min_s"),
                    "candidate_s": cold_cand.get("min_s"),
                    "delta_s": (cold_cand.get("min_s", 0.0) - cold_base.get("min_s", 0.0)),
                },
                "inc1": {
                    "baseline_s": inc1_base.get("min_s"),
                    "candidate_s": inc1_cand.get("min_s"),
                    "delta_s": (inc1_cand.get("min_s", 0.0) - inc1_base.get("min_s", 0.0)),
                },
                "inc2": {
                    "baseline_s": inc2_base.get("min_s"),
                    "candidate_s": inc2_cand.get("min_s"),
                    "delta_s": (inc2_cand.get("min_s", 0.0) - inc2_base.get("min_s", 0.0)),
                },
            },
            "storage": {
                "baseline_db_bytes": base_idx_info["db_bytes"],
                "candidate_db_bytes": cand_idx_info["db_bytes"],
                "db_bytes_delta": cand_idx_info["db_bytes"] - base_idx_info["db_bytes"],
                "v46_index_dbstat_bytes": cand_idx_info["dbstat"],
            },
            "queries": query_results,
            "noise_floor": noise_floor,
        }
        full_report["corpora"][name] = corpus_report

        # Print Markdown summary for this corpus.
        print(f"\n#### {name} Summary")
        print(
            f"- Corpus: {meta['file_count']} files, {meta['source_bytes'] / (1024*1024):.2f} MiB source, "
            f"{cold_cand.get('symbols')} symbols, {cold_cand.get('edges')} edges"
        )
        print(
            f"- Build delta (min-of-{args.build_reps}): "
            f"cold {cold_base.get('min_s', 0):.3f}s -> {cold_cand.get('min_s', 0):.3f}s "
            f"({cold_cand.get('min_s', 0) - cold_base.get('min_s', 0):+.3f}s), "
            f"inc1 {inc1_base.get('min_s', 0):.3f}s -> {inc1_cand.get('min_s', 0):.3f}s "
            f"({inc1_cand.get('min_s', 0) - inc1_base.get('min_s', 0):+.3f}s), "
            f"inc2 {inc2_base.get('min_s', 0):.3f}s -> {inc2_cand.get('min_s', 0):.3f}s "
            f"({inc2_cand.get('min_s', 0) - inc2_base.get('min_s', 0):+.3f}s)"
        )
        db_delta_mib = (cand_idx_info["db_bytes"] - base_idx_info["db_bytes"]) / (1024.0 * 1024.0)
        print(
            f"- Index bytes added: DB delta = {cand_idx_info['db_bytes'] - base_idx_info['db_bytes']:,} bytes "
            f"({db_delta_mib:+.2f} MiB); dbstat = {cand_idx_info['dbstat']}"
        )
        print("| Query | Parity | Baseline min (med..max) ms | Candidate min (med..max) ms | Delta ms | Noise floor | Base RSS (MiB) | Cand RSS (MiB) | RSS Delta (MiB) |")
        print("|---|---|---|---|---|---|---|---|---|")
        for qname, qres in query_results.items():
            b = qres["baseline"]
            c = qres["candidate"]
            nf = noise_floor[qname]
            print(
                f"| `{qres['query']}` | {'EXACT' if qres['parity_exact'] else 'DIFF'} | "
                f"{b['min_ms']:.1f} ({b['median_ms']:.1f}..{b['max_ms']:.1f}) | "
                f"{c['min_ms']:.1f} ({c['median_ms']:.1f}..{c['max_ms']:.1f}) | "
                f"{c['min_ms'] - b['min_ms']:+.1f} | "
                f"{nf['abs_delta_ms']:.1f} ms ({nf['pct_delta']:.1f}%) | "
                f"{b['rss_min_mib']:.1f} | {c['rss_min_mib']:.1f} | "
                f"{c['rss_min_mib'] - b['rss_min_mib']:+.1f} |"
            )

    report_path = out_root / "report.json"
    report_path.write_text(json.dumps(full_report, indent=2) + "\n")
    print(f"\nFull JSON report written to {report_path}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
