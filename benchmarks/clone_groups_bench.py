#!/usr/bin/env python3
"""Interleaved cold-query and build A/B benchmark for schema v46 precomputed clone groups.

Measures on one or more git repositories (default: GitPulse and DevCouncil):
- Corpus size (bytes) and tracked file count
- Store size (`before` vs `after`), bytes added, and percentage overhead
- Interleaved repeated cold queries (`--no-daemon --no-freshness-walk --json`) for:
  - `clones`
  - `diagnostics --no-churn`
  reporting min-of-N latency with spread (min/med/max ms), per-child peak RSS
  (min/med/max MiB via `os.wait4` `ru_maxrss`), and same-binary noise floor
- JSON parity check between `before` and `after` outputs
- Build-time deltas via `benchmarks/devmap_build_ab.sh` (cold, inc1, inc2) plus
  unchanged refresh timing.
"""

from __future__ import annotations

import argparse
import csv
import json
import os
import platform
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path


def ru_maxrss_to_mib(ru_maxrss: int) -> float:
    # Linux reports KiB; macOS reports bytes.
    if platform.system() == "Darwin":
        return ru_maxrss / (1024.0 * 1024.0)
    return ru_maxrss / 1024.0


def run_timed_child(cmd: list[str], cwd: Path | None = None) -> tuple[float, float, bytes, bytes, int]:
    """Run a child process and return (elapsed_ms, peak_rss_mib, stdout, stderr, exit_code)."""
    with tempfile.TemporaryFile() as out_f, tempfile.TemporaryFile() as err_f:
        t0 = time.perf_counter()
        proc = subprocess.Popen(cmd, cwd=cwd, stdout=out_f, stderr=err_f)
        _, status, rusage = os.wait4(proc.pid, 0)
        elapsed_ms = (time.perf_counter() - t0) * 1000.0
        exit_code = os.waitstatus_to_exitcode(status)
        out_f.seek(0)
        err_f.seek(0)
        stdout = out_f.read()
        stderr = err_f.read()
        peak_mib = ru_maxrss_to_mib(rusage.ru_maxrss)
        return elapsed_ms, peak_mib, stdout, stderr, exit_code


def corpus_stats(repo: Path) -> tuple[int, int]:
    """Return (tracked_file_count, total_tracked_bytes)."""
    out = subprocess.check_output(["git", "ls-files", "-z"], cwd=repo)
    files = [p for p in out.split(b"\x00") if p]
    total_bytes = 0
    for rel in files:
        p = repo / rel.decode("utf-8", errors="surrogateescape")
        try:
            total_bytes += p.stat().st_size
        except OSError:
            pass
    return len(files), total_bytes


def db_total_bytes(db: Path) -> int:
    total = 0
    for suffix in ("", "-wal"):
        p = Path(str(db) + suffix)
        if p.exists():
            total += p.stat().st_size
    return total


def build_store(binary: Path, repo: Path, db: Path, extra: list[str] | None = None) -> dict:
    cmd = [
        str(binary),
        "build",
        str(repo),
        "--db",
        str(db),
        "--json",
        "--progress",
        "never",
    ]
    if extra:
        cmd.extend(extra)
    elapsed_ms, peak_mib, stdout, stderr, rc = run_timed_child(cmd)
    if rc != 0:
        raise RuntimeError(
            f"build failed ({rc}) for {binary} on {repo}:\n{stderr.decode('utf-8', errors='replace')}"
        )
    payload = json.loads(stdout.decode("utf-8"))
    payload["_wall_ms"] = elapsed_ms
    payload["_peak_rss_mib"] = peak_mib
    return payload


def run_query(binary: Path, repo: Path, db: Path, subcmd: list[str]) -> tuple[float, float, dict]:
    cmd = [
        str(binary),
        "--no-daemon",
        "--no-freshness-walk",
        "--json",
        "--db",
        str(db),
        *subcmd,
    ]
    elapsed_ms, peak_mib, stdout, stderr, rc = run_timed_child(cmd, cwd=repo)
    if rc != 0:
        raise RuntimeError(
            f"query {subcmd} failed ({rc}) for {binary}:\n{stderr.decode('utf-8', errors='replace')}"
        )
    return elapsed_ms, peak_mib, json.loads(stdout.decode("utf-8"))


def summarize(vals: list[float]) -> dict[str, float]:
    return {
        "min": min(vals),
        "median": statistics.median(vals),
        "max": max(vals),
        "spread": max(vals) - min(vals),
    }


def strip_schema_version(obj: dict) -> dict:
    clone = json.loads(json.dumps(obj))
    if isinstance(clone, dict):
        if "schema_version" in clone:
            clone["schema_version"] = "<normalized>"
        if isinstance(clone.get("repository"), dict) and "store" in clone["repository"]:
            clone["repository"]["store"] = "<normalized>"
    return clone


def bench_repo(
    label: str,
    repo: Path,
    before_bin: Path,
    after_bin: Path,
    reps: int,
    build_reps: int,
    scratch: Path,
    build_ab_script: Path,
) -> dict:
    files_count, corpus_bytes = corpus_stats(repo)
    before_db = scratch / f"{label}-before.sqlite"
    after_db = scratch / f"{label}-after.sqlite"
    for db in (before_db, after_db):
        for sfx in ("", "-wal", "-shm", ".writer.lock"):
            p = Path(str(db) + sfx)
            if p.exists():
                p.unlink()

    print(f"[{label}] building before store ({before_bin})...", file=sys.stderr)
    before_cold = build_store(before_bin, repo, before_db, ["--full"])
    before_bytes = db_total_bytes(before_db)

    print(f"[{label}] building after store ({after_bin})...", file=sys.stderr)
    after_cold = build_store(after_bin, repo, after_db, ["--full"])
    after_bytes = db_total_bytes(after_db)

    # Unchanged incremental refresh timing (must skip LSH recomputation).
    before_noop = build_store(before_bin, repo, before_db)
    after_noop = build_store(after_bin, repo, after_db)

    queries = {
        "clones": ["clones"],
        "diagnostics_no_churn": ["diagnostics", "--no-churn"],
    }
    query_results: dict[str, dict] = {}
    for qname, subcmd in queries.items():
        b_lat, b_rss = [], []
        a_lat, a_rss = [], []
        n1_lat, n2_lat = [], []
        b_sample = None
        a_sample = None

        # Warmup once on each arm so OS page cache state is consistent, then measure interleaved.
        _, _, b_sample = run_query(before_bin, repo, before_db, subcmd)
        _, _, a_sample = run_query(after_bin, repo, after_db, subcmd)

        parity_ok = strip_schema_version(b_sample) == strip_schema_version(a_sample)

        for r in range(reps):
            order = [("before", before_bin, before_db), ("after", after_bin, after_db)]
            if r % 2 == 1:
                order.reverse()
            for arm, binary, db in order:
                ms, rss, _ = run_query(binary, repo, db, subcmd)
                if arm == "before":
                    b_lat.append(ms)
                    b_rss.append(rss)
                else:
                    a_lat.append(ms)
                    a_rss.append(rss)

            # Same-binary noise floor pair on `after`.
            ms1, _, _ = run_query(after_bin, repo, after_db, subcmd)
            ms2, _, _ = run_query(after_bin, repo, after_db, subcmd)
            n1_lat.append(ms1)
            n2_lat.append(ms2)

        noise_delta_ms = abs(min(n1_lat) - min(n2_lat))
        noise_pct = (noise_delta_ms / max(min(n1_lat), 0.001)) * 100.0
        query_results[qname] = {
            "parity_ok": parity_ok,
            "before_ms": summarize(b_lat),
            "after_ms": summarize(a_lat),
            "before_rss_mib": summarize(b_rss),
            "after_rss_mib": summarize(a_rss),
            "noise_floor_ms": noise_delta_ms,
            "noise_floor_pct": noise_pct,
        }

    build_ab = {}
    if build_reps > 0 and build_ab_script.exists():
        ab_out = scratch / f"{label}-build-ab"
        if ab_out.exists():
            shutil.rmtree(ab_out)
        print(
            f"[{label}] running devmap_build_ab.sh ({build_reps} reps)...",
            file=sys.stderr,
        )
        subprocess.run(
            [
                "bash",
                str(build_ab_script),
                str(ab_out),
                str(repo),
                str(build_reps),
                f"before={before_bin}",
                f"after={after_bin}",
            ],
            check=True,
        )
        tsv = ab_out / "runs.tsv"
        rows = list(csv.DictReader(tsv.open()))
        for kind in ("cold", "inc1", "inc2"):
            b_tot = [float(r["total"]) for r in rows if r["kind"] == kind and r["arm"] == "before"]
            a_tot = [float(r["total"]) for r in rows if r["kind"] == kind and r["arm"] == "after"]
            if b_tot and a_tot:
                build_ab[kind] = {
                    "before_s": summarize(b_tot),
                    "after_s": summarize(a_tot),
                    "delta_s": min(a_tot) - min(b_tot),
                }

    return {
        "repo": label,
        "tracked_files": files_count,
        "corpus_bytes": corpus_bytes,
        "store_before_bytes": before_bytes,
        "store_after_bytes": after_bytes,
        "store_bytes_added": after_bytes - before_bytes,
        "store_pct_added": ((after_bytes - before_bytes) / max(before_bytes, 1)) * 100.0,
        "cold_build_before_s": before_cold["timings"]["total_seconds"],
        "cold_build_after_s": after_cold["timings"]["total_seconds"],
        "unchanged_refresh_before_s": before_noop["timings"]["total_seconds"],
        "unchanged_refresh_after_s": after_noop["timings"]["total_seconds"],
        "queries": query_results,
        "build_ab": build_ab,
    }


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--before", required=True, type=Path, help="Path to baseline devmap binary")
    ap.add_argument("--after", required=True, type=Path, help="Path to v46 devmap binary")
    ap.add_argument(
        "--repo",
        action="append",
        default=[],
        help="Repo in label=/path/to/repo format (repeatable)",
    )
    ap.add_argument("--reps", type=int, default=5, help="Interleaved query repetitions (default 5)")
    ap.add_argument(
        "--build-reps",
        type=int,
        default=1,
        help="Repetitions for devmap_build_ab.sh (0 to skip, default 1)",
    )
    ap.add_argument("--out-json", type=Path, help="Optional path to write full JSON results")
    args = ap.parse_args()

    repos = args.repo or [
        "GitPulse=/app/GitPulse",
        "DevCouncil=/app/DevCouncil",
    ]
    build_ab_script = Path(__file__).resolve().parent / "devmap_build_ab.sh"

    results = []
    with tempfile.TemporaryDirectory(prefix="devmap-clone-bench-") as tmp:
        scratch = Path(tmp)
        for spec in repos:
            label, raw_path = spec.split("=", 1)
            res = bench_repo(
                label=label,
                repo=Path(raw_path),
                before_bin=args.before.resolve(),
                after_bin=args.after.resolve(),
                reps=args.reps,
                build_reps=args.build_reps,
                scratch=scratch,
                build_ab_script=build_ab_script,
            )
            results.append(res)

    if args.out_json:
        args.out_json.write_text(json.dumps(results, indent=2) + "\n")

    print("\n## Clone Groups v46 Benchmark Summary\n")
    for r in results:
        print(
            f"### {r['repo']} ({r['tracked_files']} tracked files, "
            f"{r['corpus_bytes'] / (1024 * 1024):.2f} MiB corpus)"
        )
        print(
            f"- Store size: {r['store_before_bytes'] / (1024 * 1024):.2f} MiB -> "
            f"{r['store_after_bytes'] / (1024 * 1024):.2f} MiB "
            f"(+{r['store_bytes_added'] / (1024 * 1024):.2f} MiB / "
            f"{r['store_pct_added']:+.2f}%)"
        )
        print(
            f"- Unchanged refresh: {r['unchanged_refresh_before_s']:.3f}s -> "
            f"{r['unchanged_refresh_after_s']:.3f}s "
            f"({r['unchanged_refresh_after_s'] - r['unchanged_refresh_before_s']:+.3f}s)"
        )
        if r["build_ab"]:
            for kind, stats in r["build_ab"].items():
                print(
                    f"- Build `{kind}` (min-of-N): {stats['before_s']['min']:.3f}s -> "
                    f"{stats['after_s']['min']:.3f}s ({stats['delta_s']:+.3f}s)"
                )
        print(
            "| Query | Before min/med/max (ms) | After min/med/max (ms) | Noise floor | "
            "Before RSS min/med/max (MiB) | After RSS min/med/max (MiB) | JSON Parity |"
        )
        print("|---|---:|---:|---:|---:|---:|---|")
        for qname, q in r["queries"].items():
            bm = q["before_ms"]
            am = q["after_ms"]
            br = q["before_rss_mib"]
            ar = q["after_rss_mib"]
            print(
                f"| `{qname}` | {bm['min']:.2f} / {bm['median']:.2f} / {bm['max']:.2f} | "
                f"{am['min']:.2f} / {am['median']:.2f} / {am['max']:.2f} | "
                f"{q['noise_floor_ms']:.2f} ms ({q['noise_floor_pct']:.1f}%) | "
                f"{br['min']:.2f} / {br['median']:.2f} / {br['max']:.2f} | "
                f"{ar['min']:.2f} / {ar['median']:.2f} / {ar['max']:.2f} | "
                f"{'PASS' if q['parity_ok'] else 'FAIL'} |"
            )
        print()

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
