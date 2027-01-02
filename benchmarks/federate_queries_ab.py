#!/usr/bin/env python3
"""Interleaved ABBA benchmark for multi-repo `devmap federate` queries.

Measures wall-clock latency (min-of-N, median, spread), Peak RSS (via wait4
`ru_maxrss`), and noise floor on a multi-repo workspace, while asserting JSON
output parity between Arm A (baseline) and Arm B (candidate).

Example:
    python3 benchmarks/federate_queries_ab.py \
        --a /tmp/devmap-baseline --b /tmp/devmap-candidate \
        --workspace /tmp/federate-bench-ws/workspace.json \
        --rounds 4 \
        --out benchmarks/results/federate-two-phase-dead-2027-01-01/results.json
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


def git_head(repo_root: Path) -> str:
    try:
        out = subprocess.check_output(
            ["git", "-C", str(repo_root), "rev-parse", "--short=9", "HEAD"],
            stderr=subprocess.DEVNULL,
            text=True,
        )
        return out.strip()
    except Exception:
        return "unknown"


def inspect_workspace(workspace_path: Path) -> dict:
    manifest = json.loads(workspace_path.read_text(encoding="utf-8"))
    repos = []
    total_files = 0
    total_symbols = 0
    total_edges = 0
    total_db_bytes = 0
    for entry in manifest.get("repos", []):
        root = Path(entry["root"])
        db = Path(entry["db"]) if entry.get("db") else root / ".devmap" / "codeintel" / "devmap.sqlite"
        db_bytes = db.stat().st_size
        conn = sqlite3.connect(f"file:{db}?mode=ro", uri=True)
        try:
            gen_id = conn.execute("SELECT MAX(id) FROM generations").fetchone()[0]
            files = conn.execute(
                "SELECT COUNT(*) FROM file_rows WHERE valid_from <= ? AND (valid_to IS NULL OR ? < valid_to)",
                (gen_id, gen_id),
            ).fetchone()[0]
            symbols, edges = conn.execute(
                "SELECT node_count, edge_count FROM generation_status_summary WHERE generation_id = ?",
                (gen_id,),
            ).fetchone()
        finally:
            conn.close()
        total_files += files
        total_symbols += symbols
        total_edges += edges
        total_db_bytes += db_bytes
        repos.append(
            {
                "name": entry["name"],
                "head": git_head(root),
                "files": files,
                "symbols": symbols,
                "edges": edges,
                "db_bytes": db_bytes,
            }
        )
    return {
        "repo_count": len(repos),
        "total_files": total_files,
        "total_symbols": total_symbols,
        "total_edges": total_edges,
        "total_db_bytes": total_db_bytes,
        "repos": repos,
    }


def summarize_samples(wall_ms: list[float], rss_mib: list[float]) -> dict:
    return {
        "n": len(wall_ms),
        "wall_ms_samples": [round(x, 2) for x in wall_ms],
        "wall_ms_min": round(min(wall_ms), 2),
        "wall_ms_median": round(statistics.median(wall_ms), 2),
        "wall_ms_max": round(max(wall_ms), 2),
        "wall_ms_spread": round(max(wall_ms) - min(wall_ms), 2),
        "rss_mib_samples": [round(x, 2) for x in rss_mib],
        "rss_mib_min": round(min(rss_mib), 2),
        "rss_mib_median": round(statistics.median(rss_mib), 2),
        "rss_mib_max": round(max(rss_mib), 2),
    }


def normalize_for_parity(raw: bytes, strip_freshness: bool) -> dict:
    doc = json.loads(raw.decode("utf-8"))
    if strip_freshness and isinstance(doc, dict):
        doc.pop("source_freshness", None)
    return doc


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--a", required=True, type=Path, help="Arm A (baseline) devmap binary")
    parser.add_argument("--b", required=True, type=Path, help="Arm B (candidate) devmap binary")
    parser.add_argument("--workspace", required=True, type=Path, help="Path to workspace.json")
    parser.add_argument("--impact-symbol", default="Store", help="Symbol for federate impact query")
    parser.add_argument("--rounds", type=int, default=4, help="Even number of ABBA rounds (>= 2)")
    parser.add_argument("--out", required=True, type=Path, help="Output JSON path")
    args = parser.parse_args()

    cwd = args.workspace.parent
    corpus = inspect_workspace(args.workspace)
    ws = str(args.workspace)

    # Measure process startup noise floor via `--version`.
    noise_samples: dict[str, list[float]] = {"a": [], "b": []}
    for pair in schedule(max(args.rounds, 4)):
        for arm in pair:
            bin_path = args.a if arm == "a" else args.b
            ms, _, _, _, rc = run_measured([str(bin_path), "--version"], cwd)
            if rc != 0:
                raise RuntimeError(f"{bin_path} --version exited with {rc}")
            noise_samples[arm].append(ms)

    noise_floor = {
        arm: {
            "min_ms": round(min(vals), 2),
            "median_ms": round(statistics.median(vals), 2),
            "spread_ms": round(max(vals) - min(vals), 2),
        }
        for arm, vals in noise_samples.items()
    }

    # Each case specifies (name, arm_a_args, arm_b_args, strip_freshness_for_parity).
    cases = [
        (
            "federate_status_default",
            ["--no-daemon", "--json", "federate", "status", "--workspace", ws, "--allow-external-roots"],
            ["--no-daemon", "--json", "federate", "status", "--workspace", ws, "--allow-external-roots"],
            False,
        ),
        (
            "federate_impact_hops2_check_freshness",
            [
                "--no-daemon", "--json", "federate", "impact", args.impact_symbol,
                "--workspace", ws, "--allow-external-roots", "--intra-repo-hops", "2", "--check-freshness",
            ],
            [
                "--no-daemon", "--json", "federate", "impact", args.impact_symbol,
                "--workspace", ws, "--allow-external-roots", "--intra-repo-hops", "2", "--check-freshness",
            ],
            False,
        ),
        (
            "federate_clones_default",
            ["--no-daemon", "--json", "federate", "clones", "--workspace", ws, "--allow-external-roots"],
            ["--no-daemon", "--json", "federate", "clones", "--workspace", ws, "--allow-external-roots"],
            True,
        ),
        (
            "federate_clones_check_freshness",
            ["--no-daemon", "--json", "federate", "clones", "--workspace", ws, "--allow-external-roots"],
            [
                "--no-daemon", "--json", "federate", "clones",
                "--workspace", ws, "--allow-external-roots", "--check-freshness",
            ],
            False,
        ),
        (
            "federate_dead_default",
            ["--no-daemon", "--json", "federate", "dead", "--workspace", ws, "--allow-external-roots"],
            ["--no-daemon", "--json", "federate", "dead", "--workspace", ws, "--allow-external-roots"],
            True,
        ),
    ]

    results = []
    for name, args_a, args_b, strip_freshness in cases:
        wall: dict[str, list[float]] = {"a": [], "b": []}
        rss: dict[str, list[float]] = {"a": [], "b": []}
        first_doc: dict[str, dict | None] = {"a": None, "b": None}
        for pair in schedule(args.rounds):
            for arm in pair:
                cmd = [str(args.a if arm == "a" else args.b)] + (args_a if arm == "a" else args_b)
                ms, mib, stdout, stderr, rc = run_measured(cmd, cwd)
                if rc != 0:
                    raise RuntimeError(
                        f"Case {name} arm {arm} failed (rc={rc}): {stderr.decode('utf-8', 'replace')}"
                    )
                wall[arm].append(ms)
                rss[arm].append(mib)
                if first_doc[arm] is None:
                    first_doc[arm] = normalize_for_parity(stdout, strip_freshness)
        parity_ok = first_doc["a"] == first_doc["b"]
        if not parity_ok:
            raise AssertionError(f"JSON output parity mismatch on {name} between arm A and arm B")
        sum_a = summarize_samples(wall["a"], rss["a"])
        sum_b = summarize_samples(wall["b"], rss["b"])
        results.append(
            {
                "case": name,
                "parity_ok": parity_ok,
                "a": sum_a,
                "b": sum_b,
                "delta_min_ms": round(sum_b["wall_ms_min"] - sum_a["wall_ms_min"], 2),
                "delta_median_ms": round(sum_b["wall_ms_median"] - sum_a["wall_ms_median"], 2),
                "delta_rss_mib_max": round(sum_b["rss_mib_max"] - sum_a["rss_mib_max"], 2),
            }
        )
        print(
            f"{name:38s} | A min={sum_a['wall_ms_min']:8.1f}ms (spread {sum_a['wall_ms_spread']:6.1f}ms) "
            f"RSS={sum_a['rss_mib_max']:6.1f}MiB | "
            f"B min={sum_b['wall_ms_min']:8.1f}ms (spread {sum_b['wall_ms_spread']:6.1f}ms) "
            f"RSS={sum_b['rss_mib_max']:6.1f}MiB | parity={parity_ok}",
            flush=True,
        )

    payload = {
        "platform": platform.platform(),
        "machine": platform.machine(),
        "cpu_count": os.cpu_count(),
        "rounds": args.rounds,
        "corpus": corpus,
        "noise_floor_version_cmd": noise_floor,
        "results": results,
    }
    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")
    return 0


if __name__ == "__main__":
    sys.exit(main())
