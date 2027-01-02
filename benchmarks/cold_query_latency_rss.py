#!/usr/bin/env python3
"""Interleaved cold CLI query latency and peak RSS benchmark for DevMap.

Measures repeated cold invocations (`--no-daemon --no-freshness-walk --json`) of:
  - `snapshots` (all files, default 2,000-token budget)
  - `snapshots <file>` (single file)
  - `explore <target>`
  - `impact <target>`
  - `trace <target>`
  - `neighbors <target>`
  - `deps <target>`
  - `blast --at <file>:1`
  - `affected <target>`
  - `access <target>`
  - `writers <target>`

Supports either:
  1. Paired ABBA A/B mode (`--a BASELINE_BIN --b CANDIDATE_BIN`), asserting
     identical JSON output between arms for every query and reporting latency
     delta, RSS delta, and bytes saved on disk (0 B when schema is unchanged).
  2. Single-binary profiling mode (`--bin DEVMAP_BIN`).

Example:
    python3 benchmarks/cold_query_latency_rss.py \
        --a /tmp/devmap-base --b rust/target/release/devmap \
        --corpus DevCouncil=/app/DevCouncil:/tmp/stores/devcouncil.sqlite \
        --corpus GitPulse=/app/GitPulse:/tmp/stores/gitpulse.sqlite \
        --rounds 6 --out /tmp/cold_query_bench.json
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import sqlite3
import statistics
import subprocess
import sys
import time

ARMS = ("a", "b")


def sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for block in iter(lambda: handle.read(1 << 20), b""):
            digest.update(block)
    return digest.hexdigest()


def schedule(rounds: int) -> list[tuple[str, str]]:
    """ABBA schedule: each arm leads in half the rounds."""
    if rounds < 2 or rounds % 2:
        raise ValueError("rounds must be an even integer >= 2")
    return [ARMS if r % 4 in (0, 3) else ARMS[::-1] for r in range(rounds)]


def rss_kib_from_rusage(ru_maxrss: int) -> float:
    """Convert wait4 ru_maxrss to KiB (bytes on macOS, KiB on Linux)."""
    if platform.system() == "Darwin":
        return ru_maxrss / 1024.0
    return float(ru_maxrss)


def run_measured(cmd: list[str], cwd: Path) -> tuple[float, float, bytes, bytes, int]:
    """Run cmd as a child process, returning (wall_ms, peak_rss_mib, stdout, stderr, rc)."""
    t0 = time.perf_counter()
    proc = subprocess.Popen(
        cmd,
        cwd=str(cwd),
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    assert proc.stdout is not None and proc.stderr is not None
    # Read stdout/stderr to avoid pipe deadlock, then collect exact child rusage via wait4.
    stdout_chunks: list[bytes] = []
    stderr_chunks: list[bytes] = []
    # Drain both pipes safely using communicate-equivalent selector loop before wait4.
    import selectors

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


def inspect_store(db: Path, repo: Path) -> dict:
    """Inspect store size, indexed file count, and pick deterministic file/symbol targets."""
    db_bytes = db.stat().st_size
    conn = sqlite3.connect(f"file:{db}?mode=ro", uri=True)
    try:
        gen_id = conn.execute("SELECT MAX(id) FROM generations").fetchone()[0]
        indexed_files = conn.execute(
            """
            SELECT COUNT(*)
              FROM file_rows
             WHERE valid_from <= ? AND (valid_to IS NULL OR ? < valid_to)
            """,
            (gen_id, gen_id),
        ).fetchone()[0]
        attr_rows = 0
        has_attr = conn.execute(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='attribution_chunks'"
        ).fetchone()[0]
        if has_attr:
            attr_rows = conn.execute(
                """
                SELECT COALESCE(SUM(bucket_count), 0)
                  FROM attribution_chunks
                 WHERE valid_from <= ? AND (valid_to IS NULL OR ? < valid_to)
                """,
                (gen_id, gen_id),
            ).fetchone()[0]

        # Pick a deterministic indexed file near the middle of path order.
        file_row = conn.execute(
            """
            SELECT p.path
              FROM file_rows r
              JOIN paths p ON p.id = r.file_id
             WHERE r.valid_from <= ? AND (r.valid_to IS NULL OR ? < r.valid_to)
             ORDER BY p.path ASC
             LIMIT 1 OFFSET ?
            """,
            (gen_id, gen_id, max(0, indexed_files // 2)),
        ).fetchone()
        sample_file = file_row[0] if file_row else ""

        # Pick a deterministic exported function/method symbol for explore/impact/blast.
        sym_row = conn.execute(
            """
            SELECT n.qualified_name, p.path, n.span_start
              FROM file_rows r
              JOIN paths p ON p.id = r.file_id
              JOIN payload_nodes n ON n.payload_id = r.payload_id
             WHERE r.valid_from <= ? AND (r.valid_to IS NULL OR ? < r.valid_to)
               AND n.kind IN ('Function', 'Method')
               AND n.is_exported = 1
             ORDER BY n.qualified_name ASC
             LIMIT 1
            """,
            (gen_id, gen_id),
        ).fetchone()
        sample_symbol = sym_row[0] if sym_row else sample_file
        blast_row = conn.execute(
            """
            SELECT p.path, n.span_start
              FROM file_rows r
              JOIN paths p ON p.id = r.file_id
              JOIN payload_nodes n ON n.payload_id = r.payload_id
             WHERE r.valid_from <= ? AND (r.valid_to IS NULL OR ? < r.valid_to)
               AND n.kind IN ('Function', 'Method')
               AND n.is_exported = 1
               AND n.is_test_scoped = 0
             ORDER BY n.qualified_name ASC
             LIMIT 1
            """,
            (gen_id, gen_id),
        ).fetchone()
        if blast_row:
            blast_path, span_start = blast_row[0], int(blast_row[1])
            src_path = repo / blast_path
            if src_path.is_file():
                line_no = src_path.read_bytes()[:span_start].count(b"\n") + 1
            else:
                line_no = 1
            sample_blast_at = f"{blast_path}:{line_no}"
        else:
            sample_blast_at = f"{sample_file}:1"
    finally:
        conn.close()

    return {
        "db_path": str(db),
        "db_bytes": db_bytes,
        "db_mib": round(db_bytes / (1024.0 * 1024.0), 2),
        "generation_id": gen_id,
        "indexed_files": indexed_files,
        "scoped_attribution_rows": attr_rows,
        "default_file": sample_file,
        "default_symbol": sample_symbol,
        "default_blast_at": sample_blast_at,
    }


def measure_noise_floor(binary: Path, cwd: Path, samples: int = 5) -> float:
    """Measure process spawn floor in ms via `devmap --version`."""
    times = []
    for _ in range(samples):
        wall_ms, _, _, _, rc = run_measured([str(binary), "--version"], cwd)
        if rc == 0:
            times.append(wall_ms)
    return round(min(times), 2) if times else 0.0


def summarize_samples(latencies: list[float], rss_values: list[float]) -> dict:
    min_ms = min(latencies)
    med_ms = statistics.median(latencies)
    max_ms = max(latencies)
    return {
        "n": len(latencies),
        "min_ms": round(min_ms, 2),
        "median_ms": round(med_ms, 2),
        "max_ms": round(max_ms, 2),
        "spread_ms": round(max_ms - min_ms, 2),
        "peak_rss_mib_median": round(statistics.median(rss_values), 2),
        "peak_rss_mib_max": round(max(rss_values), 2),
    }


def parse_corpus_spec(raw: str) -> tuple[str, Path, Path]:
    """Parse NAME=REPO_DIR[:DB_PATH]."""
    if "=" not in raw:
        raise ValueError(f"invalid --corpus '{raw}', expected NAME=REPO_DIR[:DB_PATH]")
    name, rest = raw.split("=", 1)
    if ":" in rest:
        repo_str, db_str = rest.split(":", 1)
        repo = Path(repo_str).resolve()
        db = Path(db_str).resolve()
    else:
        repo = Path(rest).resolve()
        db = repo / ".devmap" / "devmap.sqlite"
    return name, repo, db


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--a", type=Path, help="Baseline devmap binary (ABBA arm A)")
    parser.add_argument("--b", type=Path, help="Candidate devmap binary (ABBA arm B)")
    parser.add_argument("--bin", type=Path, help="Single devmap binary (non-A/B mode)")
    parser.add_argument(
        "--corpus",
        action="append",
        required=True,
        help="Corpus spec NAME=REPO_DIR[:DB_PATH] (repeatable)",
    )
    parser.add_argument("--file", help="Override single-file snapshots target")
    parser.add_argument("--symbol", help="Override explore/impact symbol target")
    parser.add_argument("--rounds", type=int, default=6, help="Even number of ABBA rounds (default 6)")
    parser.add_argument("--out", type=Path, help="Optional JSON report output path")
    args = parser.parse_args()

    if args.bin:
        ab_mode = False
        binaries = {"b": args.bin.resolve()}
    elif args.a and args.b:
        ab_mode = True
        binaries = {"a": args.a.resolve(), "b": args.b.resolve()}
        if sha256(binaries["a"]) == sha256(binaries["b"]):
            raise SystemExit("error: --a and --b are identical executables")
    else:
        raise SystemExit("error: pass either --bin PATH or both --a PATH and --b PATH")

    order = schedule(args.rounds) if ab_mode else [("b",) for _ in range(args.rounds)]

    report: dict = {
        "mode": "abba" if ab_mode else "single",
        "rounds": args.rounds,
        "binaries": {k: {"path": str(v), "sha256": sha256(v)} for k, v in binaries.items()},
        "corpora": [],
    }

    for spec in args.corpus:
        name, repo, db = parse_corpus_spec(spec)
        if not db.exists():
            raise SystemExit(f"error: store not found for {name}: {db}")
        meta = inspect_store(db, repo)
        file_target = args.file or meta["default_file"]
        symbol_target = args.symbol or meta["default_symbol"]
        blast_target = meta["default_blast_at"]
        noise_floor_ms = measure_noise_floor(binaries["b"], repo)

        queries = [
            ("snapshots_all", ["snapshots"]),
            ("snapshots_file", ["snapshots", file_target]),
            ("explore", ["explore", symbol_target]),
            ("impact", ["impact", symbol_target]),
            ("trace", ["trace", symbol_target]),
            ("neighbors", ["neighbors", symbol_target]),
            ("deps", ["deps", symbol_target]),
            ("blast", ["blast", "--at", blast_target]),
            ("affected", ["affected", symbol_target]),
            ("access", ["access", symbol_target]),
            ("writers", ["writers", symbol_target]),
        ]

        corpus_entry = {
            "name": name,
            "repo": str(repo),
            "store": meta,
            "bytes_saved_on_disk": 0,
            "noise_floor_ms": noise_floor_ms,
            "queries": {},
        }

        print(
            f"\n=== Corpus: {name} | store={meta['db_mib']} MiB "
            f"| indexed_files={meta['indexed_files']} "
            f"| attr_rows={meta['scoped_attribution_rows']} "
            f"| disk_delta=0 B | noise_floor={noise_floor_ms} ms ==="
        )

        for qname, qargs in queries:
            latencies: dict[str, list[float]] = {k: [] for k in binaries}
            rss_vals: dict[str, list[float]] = {k: [] for k in binaries}
            canonical_payloads: dict[str, str] = {}

            for round_idx, arms in enumerate(order):
                for arm in arms:
                    cmd = [
                        str(binaries[arm]),
                        "--db",
                        str(db),
                        "--no-daemon",
                        "--no-freshness-walk",
                        "--json",
                        *qargs,
                    ]
                    wall_ms, peak_rss_mib, stdout, stderr, rc = run_measured(cmd, repo)
                    if rc != 0:
                        raise SystemExit(
                            f"{name}/{qname} round {round_idx} arm {arm} failed (rc={rc}): "
                            f"{stderr.decode(errors='replace')[-1500:]}"
                        )
                    parsed = json.loads(stdout.decode())
                    canon = json.dumps(parsed, sort_keys=True)
                    if arm not in canonical_payloads:
                        canonical_payloads[arm] = canon
                    latencies[arm].append(wall_ms)
                    rss_vals[arm].append(peak_rss_mib)

            parity = "n/a"
            if ab_mode:
                if canonical_payloads["a"] != canonical_payloads["b"]:
                    raise SystemExit(
                        f"PARITY FAILURE on {name}/{qname}: arm A and arm B JSON outputs differ"
                    )
                parity = "identical"

            q_summary = {
                "args": qargs,
                "parity": parity,
                "arms": {
                    arm: summarize_samples(latencies[arm], rss_vals[arm]) for arm in binaries
                },
            }
            if ab_mode:
                a_s = q_summary["arms"]["a"]
                b_s = q_summary["arms"]["b"]
                q_summary["delta"] = {
                    "min_ms_saved": round(a_s["min_ms"] - b_s["min_ms"], 2),
                    "median_ms_saved": round(a_s["median_ms"] - b_s["median_ms"], 2),
                    "speedup_median": round(
                        a_s["median_ms"] / b_s["median_ms"], 2
                    )
                    if b_s["median_ms"] > 0
                    else None,
                    "peak_rss_mib_saved": round(
                        a_s["peak_rss_mib_median"] - b_s["peak_rss_mib_median"], 2
                    ),
                }
                print(
                    f"  {qname:15s} | A min/med(spread)={a_s['min_ms']:7.2f}/{a_s['median_ms']:7.2f}({a_s['spread_ms']:5.2f}) ms "
                    f"RSS={a_s['peak_rss_mib_median']:6.2f} MiB "
                    f"| B min/med(spread)={b_s['min_ms']:7.2f}/{b_s['median_ms']:7.2f}({b_s['spread_ms']:5.2f}) ms "
                    f"RSS={b_s['peak_rss_mib_median']:6.2f} MiB "
                    f"| saved={q_summary['delta']['median_ms_saved']:+7.2f} ms, {q_summary['delta']['peak_rss_mib_saved']:+6.2f} MiB "
                    f"| parity={parity}"
                )
            else:
                b_s = q_summary["arms"]["b"]
                print(
                    f"  {qname:15s} | min/med(spread)={b_s['min_ms']:7.2f}/{b_s['median_ms']:7.2f}({b_s['spread_ms']:5.2f}) ms "
                    f"| peak_rss_med={b_s['peak_rss_mib_median']:6.2f} MiB (max={b_s['peak_rss_mib_max']:6.2f} MiB)"
                )
            corpus_entry["queries"][qname] = q_summary

        report["corpora"].append(corpus_entry)

    if args.out:
        args.out.parent.mkdir(parents=True, exist_ok=True)
        args.out.write_text(json.dumps(report, indent=2) + "\n")
        print(f"\nWrote benchmark report to {args.out}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
