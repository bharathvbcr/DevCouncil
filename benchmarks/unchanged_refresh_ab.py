#!/usr/bin/env python3
"""Interleaved benchmark of unchanged `devmap build --json` and `devmap status --json`.

Measures steady-state unchanged refresh wall time and peak RSS across one or
more `devmap` binaries (A/B comparison plus A/A noise floor).

Reports:
  - corpus size (MiB) and tracked file count
  - store size (MiB)
  - interleaved repeated runs (rotated order per round)
  - min-of-N, median, max, and spread (max - min)
  - A/A noise floor (consecutive same-arm pair deltas)
  - peak RSS (MiB, measured via `/usr/bin/time -v` or `resource.getrusage`)

Usage:
    python3 benchmarks/unchanged_refresh_ab.py \\
        --corpus /path/to/repo \\
        --arm baseline=/path/to/old/devmap \\
        --arm candidate=/path/to/new/devmap \\
        --rounds 7 \\
        --out /tmp/unchanged_bench
"""
from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import re
import resource
import shutil
import statistics
import subprocess
import sys
import tempfile
import time


def corpus_stats(corpus: Path) -> tuple[int, int]:
    """Return (tracked_file_count, total_bytes) for a git repo or directory."""
    try:
        out = subprocess.check_output(
            ["git", "-C", str(corpus), "ls-files", "-z"],
            stderr=subprocess.DEVNULL,
        )
        files = [p for p in out.decode("utf-8", errors="replace").split("\0") if p]
        total_bytes = 0
        for rel in files:
            fp = corpus / rel
            if fp.is_file() and not fp.is_symlink():
                total_bytes += fp.stat().st_size
        return len(files), total_bytes
    except Exception:
        count = 0
        total_bytes = 0
        for root, dirs, filenames in os.walk(corpus):
            dirs[:] = [d for d in dirs if d not in {".git", "target", "node_modules", ".devmap"}]
            for fn in filenames:
                fp = Path(root) / fn
                if fp.is_file() and not fp.is_symlink():
                    count += 1
                    total_bytes += fp.stat().st_size
        return count, total_bytes


def store_size_bytes(db: Path) -> int:
    total = 0
    for suffix in ("", "-wal", "-shm"):
        p = Path(str(db) + suffix)
        if p.exists():
            total += p.stat().st_size
    return total


def run_timed_with_rss(cmd: list[str]) -> tuple[float, float, dict]:
    """Run `cmd` and return (wall_seconds, peak_rss_mib, parsed_json)."""
    if hasattr(os, "wait4"):
        with (
            tempfile.TemporaryFile(mode="w+b") as stdout_f,
            tempfile.TemporaryFile(mode="w+b") as stderr_f,
        ):
            t0 = time.perf_counter()
            proc = subprocess.Popen(cmd, stdout=stdout_f, stderr=stderr_f)
            _, status, rusage = os.wait4(proc.pid, 0)
            elapsed = time.perf_counter() - t0
            proc.returncode = os.waitstatus_to_exitcode(status)
            stdout_f.seek(0)
            stderr_f.seek(0)
            stdout_text = stdout_f.read().decode("utf-8", errors="replace")
            stderr_text = stderr_f.read().decode("utf-8", errors="replace")
            if proc.returncode != 0:
                raise RuntimeError(
                    f"command failed ({proc.returncode}): {' '.join(cmd)}\n{stderr_text}"
                )
            ru = rusage.ru_maxrss
            peak_rss_mib = (
                (ru / (1024.0 * 1024.0)) if sys.platform == "darwin" else (ru / 1024.0)
            )
            payload = json.loads(stdout_text)
            return elapsed, peak_rss_mib, payload

    gnu_time = shutil.which("/usr/bin/time") or shutil.which("gtime")
    if gnu_time:
        with tempfile.NamedTemporaryFile(prefix="devmap_rss_", delete=False) as tf:
            rss_file = Path(tf.name)
        try:
            t0 = time.perf_counter()
            proc = subprocess.run(
                [gnu_time, "-f", "%M", "-o", str(rss_file), *cmd],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                check=False,
            )
            elapsed = time.perf_counter() - t0
            if proc.returncode != 0:
                raise RuntimeError(
                    f"command failed ({proc.returncode}): {' '.join(cmd)}\n{proc.stderr}"
                )
            rss_raw = rss_file.read_text().strip()
            peak_rss_kib = int(re.findall(r"\d+", rss_raw)[-1])
            peak_rss_mib = peak_rss_kib / 1024.0
            payload = json.loads(proc.stdout)
            return elapsed, peak_rss_mib, payload
        finally:
            rss_file.unlink(missing_ok=True)

    # Portable fallback if neither os.wait4 nor GNU time is available.
    t0 = time.perf_counter()
    proc = subprocess.run(
        cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, check=False
    )
    elapsed = time.perf_counter() - t0
    if proc.returncode != 0:
        raise RuntimeError(
            f"command failed ({proc.returncode}): {' '.join(cmd)}\n{proc.stderr}"
        )
    ru = resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss
    peak_rss_mib = (ru / (1024.0 * 1024.0)) if sys.platform == "darwin" else (ru / 1024.0)
    payload = json.loads(proc.stdout)
    return elapsed, peak_rss_mib, payload


def find_stage_sec(timings: dict, name: str) -> float | None:
    def walk(stages: list[dict]) -> float | None:
        for s in stages:
            if s.get("stage") == name:
                return float(s["seconds"])
            hit = walk(s.get("sub", []))
            if hit is not None:
                return hit
        return None

    return walk(timings.get("stages", []))


def summarize(values: list[float]) -> dict[str, float]:
    mn = min(values)
    mx = max(values)
    med = statistics.median(values)
    return {
        "n": len(values),
        "min": mn,
        "median": med,
        "max": mx,
        "spread": mx - mn,
    }


def noise_floor(values: list[float]) -> float:
    """Median absolute relative delta between consecutive runs of the same arm."""
    if len(values) < 2:
        return 0.0
    rel = [
        abs(b - a) / max(min(a, b), 1e-9)
        for a, b in zip(values, values[1:])
    ]
    return statistics.median(rel)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--corpus", required=True, type=Path, help="Repository root to benchmark")
    parser.add_argument(
        "--arm",
        action="append",
        required=True,
        help="Arm in label=/path/to/devmap format (may be specified multiple times)",
    )
    parser.add_argument("--rounds", type=int, default=5, help="Number of interleaved rounds")
    parser.add_argument("--out", type=Path, required=True, help="Output directory for results")
    args = parser.parse_args()

    corpus = args.corpus.resolve()
    args.out.mkdir(parents=True, exist_ok=True)

    arms: list[tuple[str, Path]] = []
    for spec in args.arm:
        if "=" not in spec:
            parser.error(f"--arm must be label=/path/to/bin, got: {spec}")
        label, binary = spec.split("=", 1)
        bin_path = Path(binary).resolve()
        if not bin_path.is_file():
            parser.error(f"binary not found for arm {label}: {bin_path}")
        arms.append((label, bin_path))

    file_count, corpus_bytes = corpus_stats(corpus)
    corpus_mib = corpus_bytes / (1024.0 * 1024.0)

    # Seed one isolated store per arm with an initial cold build + warm-up pass.
    arm_dbs: dict[str, Path] = {}
    arm_store_mib: dict[str, float] = {}
    for label, binary in arms:
        db = args.out / f"{label}.sqlite"
        for suffix in ("", "-wal", "-shm", ".fts-watermark", ".csr", ".artifacts.json"):
            Path(str(db) + suffix).unlink(missing_ok=True)
        subprocess.run(
            [str(binary), "--db", str(db), "--json", "build", str(corpus)],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
            check=True,
        )
        # One warm-up unchanged build to stabilize OS page cache and watermark.
        subprocess.run(
            [str(binary), "--db", str(db), "--json", "build", str(corpus)],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
            check=True,
        )
        arm_dbs[label] = db
        arm_store_mib[label] = store_size_bytes(db) / (1024.0 * 1024.0)

    records: list[dict] = []
    for r in range(args.rounds):
        order = arms[r % len(arms) :] + arms[: r % len(arms)]
        for label, binary in order:
            db = arm_dbs[label]
            b_sec, b_rss, b_json = run_timed_with_rss(
                [str(binary), "--db", str(db), "--json", "build", str(corpus)]
            )
            if not b_json.get("unchanged"):
                raise RuntimeError(f"arm {label} round {r}: build did not report unchanged=true")
            fts_sec = find_stage_sec(b_json.get("timings", {}), "store:fts_check")
            records.append(
                {
                    "arm": label,
                    "round": r,
                    "op": "build_unchanged",
                    "wall_s": b_sec,
                    "peak_rss_mib": b_rss,
                    "fts_check_s": fts_sec,
                    "files": b_json.get("files"),
                }
            )

            s_sec, s_rss, s_json = run_timed_with_rss(
                [str(binary), "--db", str(db), "--json", "status"]
            )
            if s_json.get("search_index_damaged"):
                raise RuntimeError(f"arm {label} round {r}: status reported search_index_damaged")
            records.append(
                {
                    "arm": label,
                    "round": r,
                    "op": "status",
                    "wall_s": s_sec,
                    "peak_rss_mib": s_rss,
                    "fts_check_s": None,
                    "files": b_json.get("files"),
                }
            )

    summary_out: dict = {
        "corpus": str(corpus),
        "tracked_files": file_count,
        "corpus_mib": round(corpus_mib, 2),
        "rounds": args.rounds,
        "arms": {},
    }

    lines = [
        f"Corpus: {corpus} ({file_count} tracked files, {corpus_mib:.2f} MiB)",
        f"Rounds: {args.rounds} (interleaved, rotated order per round)",
        "",
    ]

    for label, _ in arms:
        summary_out["arms"][label] = {"store_mib": round(arm_store_mib[label], 2)}
        lines.append(f"Arm: {label} (store: {arm_store_mib[label]:.2f} MiB)")
        for op in ("build_unchanged", "status"):
            op_recs = [rec for rec in records if rec["arm"] == label and rec["op"] == op]
            wall_stats = summarize([rec["wall_s"] for rec in op_recs])
            rss_stats = summarize([rec["peak_rss_mib"] for rec in op_recs])
            nf = noise_floor([rec["wall_s"] for rec in op_recs])
            summary_out["arms"][label][op] = {
                "wall_s": wall_stats,
                "peak_rss_mib": rss_stats,
                "noise_floor_rel": nf,
            }
            lines.append(
                f"  {op:16s}  min={wall_stats['min']:.4f}s  med={wall_stats['median']:.4f}s  "
                f"max={wall_stats['max']:.4f}s  spread={wall_stats['spread']:.4f}s  "
                f"noise_floor={nf * 100:.1f}%  peak_rss_min={rss_stats['min']:.1f} MiB  "
                f"peak_rss_max={rss_stats['max']:.1f} MiB"
            )
        lines.append("")

    if len(arms) == 2:
        a_label, b_label = arms[0][0], arms[1][0]
        lines.append(f"Delta ({b_label} vs {a_label}, min-of-N):")
        for op in ("build_unchanged", "status"):
            a_min = summary_out["arms"][a_label][op]["wall_s"]["min"]
            b_min = summary_out["arms"][b_label][op]["wall_s"]["min"]
            a_rss = summary_out["arms"][a_label][op]["peak_rss_mib"]["min"]
            b_rss = summary_out["arms"][b_label][op]["peak_rss_mib"]["min"]
            wall_pct = ((b_min - a_min) / max(a_min, 1e-9)) * 100.0
            rss_pct = ((b_rss - a_rss) / max(a_rss, 1e-9)) * 100.0
            lines.append(
                f"  {op:16s}  wall: {a_min:.4f}s -> {b_min:.4f}s ({wall_pct:+.1f}%)  "
                f"peak_rss: {a_rss:.1f} -> {b_rss:.1f} MiB ({rss_pct:+.1f}%)"
            )

    report = "\n".join(lines) + "\n"
    (args.out / "runs.json").write_text(json.dumps(records, indent=2) + "\n")
    (args.out / "summary.json").write_text(json.dumps(summary_out, indent=2) + "\n")
    (args.out / "summary.txt").write_text(report)
    print(report, end="")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
