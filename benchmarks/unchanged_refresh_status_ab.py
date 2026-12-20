#!/usr/bin/env python3
"""Interleaved ABBA benchmark for unchanged `devmap build` and `devmap status`.

Measures cold-process wall time (ms) and peak RSS (MiB) for:
  - unchanged `devmap build --no-daemon --json .`
  - `devmap status --no-daemon --json`

Reports:
  - Corpus size (MiB) and tracked file count
  - Store size (MiB)
  - Interleaved ABBA repeated runs
  - Min, median, max, and spread (max - min)
  - A/A noise floor (median absolute difference between consecutive baseline runs)
  - Peak RSS (MiB)
  - Strict JSON parity between baseline (`--a`) and candidate (`--b`) on
    `status --json` and sample queries (`search`, `explore`).

Supports:
  1. Paired ABBA A/B mode (`--a BASELINE_BIN --b CANDIDATE_BIN`)
  2. Single-binary profiling mode (`--bin DEVMAP_BIN`)
"""
from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import platform
import selectors
import sqlite3
import statistics
import subprocess
import sys
import time

ARMS = ("a", "b")


def schedule(rounds: int) -> list[tuple[str, str]]:
    """ABBA schedule: each arm leads in half the rounds."""
    if rounds < 2 or rounds % 2:
        raise ValueError("rounds must be an even integer >= 2")
    return [ARMS if r % 4 in (0, 3) else ARMS[::-1] for r in range(rounds)]


def rss_kib_from_rusage(ru_maxrss: int) -> float:
    if platform.system() == "Darwin":
        return ru_maxrss / 1024.0
    return float(ru_maxrss)


def run_measured(cmd: list[str], cwd: Path) -> tuple[float, float, bytes, bytes, int]:
    t0 = time.perf_counter()
    proc = subprocess.Popen(
        cmd,
        cwd=str(cwd),
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    assert proc.stdout is not None and proc.stderr is not None
    stdout_chunks: list[bytes] = []
    stderr_chunks: list[bytes] = []
    sel = selectors.DefaultSelector()
    sel.register(proc.stdout, selectors.EVENT_READ, stdout_chunks)
    sel.register(proc.stderr, selectors.EVENT_READ, stderr_chunks)
    open_streams = 2
    while open_streams > 0:
        for key, _ in sel.select():
            data = os.read(key.fd, 65536)
            if not data:
                sel.unregister(key.fileobj)
                open_streams -= 1
            else:
                key.data.append(data)
    sel.close()
    proc.stdout.close()
    proc.stderr.close()

    _, status, rusage = os.wait4(proc.pid, 0)
    wall_ms = (time.perf_counter() - t0) * 1000.0
    rc = os.waitstatus_to_exitcode(status)
    proc.returncode = rc
    peak_rss_mib = rss_kib_from_rusage(rusage.ru_maxrss) / 1024.0
    return wall_ms, peak_rss_mib, b"".join(stdout_chunks), b"".join(stderr_chunks), rc


def corpus_stats(repo: Path) -> tuple[int, float]:
    out = subprocess.check_output(["git", "ls-files", "-z"], cwd=str(repo))
    files = [p for p in out.decode("utf-8", errors="replace").split("\0") if p]
    total_bytes = 0
    for rel in files:
        fpath = repo / rel
        if fpath.is_file():
            total_bytes += fpath.stat().st_size
    return len(files), total_bytes / (1024.0 * 1024.0)


def sample_symbol(db: Path) -> str | None:
    conn = sqlite3.connect(f"file:{db}?mode=ro", uri=True)
    try:
        row = conn.execute(
            "SELECT name FROM payload_nodes WHERE length(name) >= 6 ORDER BY payload_id, ord_in_file LIMIT 1"
        ).fetchone()
        return row[0] if row else None
    finally:
        conn.close()


def summarize(samples_ms: list[float], rss_mib: list[float]) -> dict:
    mn = min(samples_ms)
    med = statistics.median(samples_ms)
    mx = max(samples_ms)
    spread = mx - mn
    diffs = [abs(samples_ms[i] - samples_ms[i - 1]) for i in range(1, len(samples_ms))]
    noise_floor_ms = statistics.median(diffs) if diffs else 0.0
    return {
        "n": len(samples_ms),
        "min_ms": round(mn, 2),
        "median_ms": round(med, 2),
        "max_ms": round(mx, 2),
        "spread_ms": round(spread, 2),
        "noise_floor_ms": round(noise_floor_ms, 2),
        "peak_rss_mib_min": round(min(rss_mib), 2),
        "peak_rss_mib_median": round(statistics.median(rss_mib), 2),
        "peak_rss_mib_max": round(max(rss_mib), 2),
        "samples_ms": [round(x, 2) for x in samples_ms],
        "rss_mib": [round(x, 2) for x in rss_mib],
    }


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo", required=True, type=Path, help="Path to git corpus")
    parser.add_argument("--db", required=True, type=Path, help="Path to devmap.sqlite store")
    parser.add_argument("--a", type=Path, help="Baseline devmap binary")
    parser.add_argument("--b", type=Path, help="Candidate devmap binary")
    parser.add_argument("--bin", type=Path, help="Single devmap binary for profiling mode")
    parser.add_argument("--rounds", type=int, default=6, help="Number of rounds (even >= 2)")
    parser.add_argument("--out", type=Path, help="Optional JSON output path")
    args = parser.parse_args()

    repo = args.repo.resolve()
    db = args.db.resolve()
    tracked_files, corpus_mib = corpus_stats(repo)
    store_mib = db.stat().st_size / (1024.0 * 1024.0) if db.exists() else 0.0

    commands = {
        "unchanged_build": ["--no-daemon", "--db", str(db), "--json", "build", "."],
        "status": ["--no-daemon", "--db", str(db), "--json", "status"],
    }

    if args.bin:
        bins = {"candidate": str(args.bin.resolve())}
        arms = ("candidate",)
        sched = [("candidate",) for _ in range(args.rounds)]
    elif args.a and args.b:
        bins = {"a": str(args.a.resolve()), "b": str(args.b.resolve())}
        arms = ARMS
        sched = schedule(args.rounds)
    else:
        parser.error("Provide either --bin or both --a and --b")

    results: dict[str, dict[str, dict]] = {}
    parity_checks: dict[str, bool] = {}

    for label, cmd_tail in commands.items():
        wall_by_arm: dict[str, list[float]] = {arm: [] for arm in arms}
        rss_by_arm: dict[str, list[float]] = {arm: [] for arm in arms}
        last_payload: dict[str, dict] = {}
        for round_arms in sched:
            for arm in round_arms:
                cmd = [bins[arm], *cmd_tail]
                wall_ms, rss_mib, stdout, stderr, rc = run_measured(cmd, repo)
                if rc != 0:
                    sys.stderr.write(
                        f"ERROR: {label} arm={arm} rc={rc}\n{stderr.decode('utf-8', errors='replace')}\n"
                    )
                    return 1
                payload = json.loads(stdout.decode("utf-8"))
                if label == "unchanged_build" and not payload.get("unchanged"):
                    sys.stderr.write(f"ERROR: arm={arm} did not report unchanged=true\n")
                    return 1
                wall_by_arm[arm].append(wall_ms)
                rss_by_arm[arm].append(rss_mib)
                last_payload[arm] = payload
        results[label] = {
            arm: summarize(wall_by_arm[arm], rss_by_arm[arm]) for arm in arms
        }
        if label == "status" and "a" in last_payload and "b" in last_payload:
            parity_checks["status"] = last_payload["a"] == last_payload["b"]
            if not parity_checks["status"]:
                sys.stderr.write("ERROR: status --json parity mismatch between arms a and b\n")
                return 1

    # Query parity check between arms when in A/B mode.
    sym = sample_symbol(db)
    if sym and "a" in bins and "b" in bins:
        for qname, qargs in (
            ("search", ["--no-daemon", "--db", str(db), "--json", "search", sym]),
            ("explore", ["--no-daemon", "--db", str(db), "--json", "explore", sym]),
        ):
            _, _, out_a, err_a, rc_a = run_measured([bins["a"], *qargs], repo)
            _, _, out_b, err_b, rc_b = run_measured([bins["b"], *qargs], repo)
            if rc_a != 0 or rc_b != 0:
                sys.stderr.write(
                    f"ERROR: query {qname} failed rc_a={rc_a} rc_b={rc_b}\n"
                    f"{err_a.decode('utf-8', errors='replace')}\n{err_b.decode('utf-8', errors='replace')}\n"
                )
                return 1
            parity_checks[qname] = json.loads(out_a) == json.loads(out_b)
            if not parity_checks[qname]:
                sys.stderr.write(f"ERROR: query {qname} parity mismatch between arms a and b\n")
                return 1

    report = {
        "corpus": {
            "repo": str(repo),
            "tracked_files": tracked_files,
            "corpus_mib": round(corpus_mib, 2),
            "store_mib": round(store_mib, 2),
        },
        "rounds": args.rounds,
        "results": results,
        "parity": parity_checks,
    }
    text = json.dumps(report, indent=2)
    print(text)
    if args.out:
        args.out.parent.mkdir(parents=True, exist_ok=True)
        args.out.write_text(text + "\n", encoding="utf-8")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
