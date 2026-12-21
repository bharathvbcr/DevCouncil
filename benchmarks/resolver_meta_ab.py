#!/usr/bin/env python3
"""Interleaved ABBA A/B benchmark for Resolver snapshot & memory footprint.

Measures, on a frozen corpus (e.g., ``git archive`` of ``GitPulse@fbfaa116e``):
- Cold ``devmap build --full`` peak RSS (MiB) and wall time (s)
- On-disk ``resolver-index.bin.zst`` size (bytes)
- Incremental 1-file delta build (``inc2``) peak RSS (MiB), wall time (s),
  and ``delta_index_used`` verification
- Query latency (ms) for ``status`` and ``search`` before and after ``inc2``
- Strict graph-count and query-output parity between arms A and B

Usage:
    python3 benchmarks/resolver_meta_ab.py \
        --a /tmp/devmap-baseline \
        --b /tmp/devmap-candidate \
        --corpus /tmp/gitpulse-fbfaa116e \
        --edit-file src/status.ts \
        --rounds 4 \
        --out benchmarks/results/resolver-meta-2026-12-20
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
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
    """ABBA: each arm leads in half the rounds and in each half-block."""
    if rounds < 2 or rounds % 2:
        raise ValueError("rounds must be an even number of at least 2")
    return [ARMS if r % 4 in (0, 3) else ARMS[::-1] for r in range(rounds)]


def summarize(values: list[float]) -> dict[str, float | int]:
    return {
        "n": len(values),
        "min": round(min(values), 3),
        "median": round(statistics.median(values), 3),
        "max": round(max(values), 3),
    }


def run_with_rusage(
    cmd: list[str], env: dict[str, str] | None = None
) -> tuple[int, str, str, float, float]:
    """Run command and return (exit_code, stdout, stderr, wall_s, peak_rss_mib)."""
    begin = time.perf_counter()
    proc = subprocess.Popen(
        cmd,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        env=env,
    )
    assert proc.stdout is not None and proc.stderr is not None
    # Read pipes while process runs; wait4 collects kernel ru_maxrss.
    stdout_bytes = proc.stdout.read()
    stderr_bytes = proc.stderr.read()
    _, status, rusage = os.wait4(proc.pid, 0)
    wall = time.perf_counter() - begin
    proc.returncode = os.waitstatus_to_exitcode(status)
    # On Linux ru_maxrss is in KiB; on macOS it is in bytes.
    if sys.platform == "darwin":
        peak_rss_mib = rusage.ru_maxrss / (1024.0 * 1024.0)
    else:
        peak_rss_mib = rusage.ru_maxrss / 1024.0
    return (
        proc.returncode,
        stdout_bytes.decode("utf-8", errors="replace"),
        stderr_bytes.decode("utf-8", errors="replace"),
        wall,
        peak_rss_mib,
    )


def find_resolver_sidecar(state_dir: Path) -> Path | None:
    if not state_dir.exists():
        return None
    matches = sorted(state_dir.glob("resolution-delta-*/resolver-index.bin.zst"))
    return matches[0] if matches else None


def run_queries(
    binary: Path, corpus: Path, state_dir: Path, env: dict[str, str]
) -> tuple[float, dict]:
    """Run representative read queries and return (total_ms, normalized_outputs)."""
    db = state_dir / "codeintel" / "devmap.sqlite"
    queries = [
        ("status", [str(binary), "--db", str(db), "--json", "status"]),
        ("search", [str(binary), "--db", str(db), "--json", "search", "status"]),
    ]
    total_ms = 0.0
    outputs: dict[str, object] = {}
    for name, cmd in queries:
        begin = time.perf_counter()
        done = subprocess.run(cmd, cwd=str(corpus), env=env, capture_output=True, text=True)
        elapsed_ms = (time.perf_counter() - begin) * 1000.0
        if done.returncode != 0:
            raise SystemExit(f"query {name} failed: {done.stderr[-1000:]}")
        total_ms += elapsed_ms
        payload = json.loads(done.stdout.splitlines()[0])
        if name == "status":
            outputs[name] = {
                "counts": payload.get("counts"),
                "index_state": payload.get("index_state"),
            }
        else:
            items = payload.get("items", [])
            outputs[name] = {
                "shown": len(items),
                "hidden": payload.get("hidden"),
                "top5": [i.get("qualified_name") for i in items[:5]],
            }
    return total_ms, outputs


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--a", type=Path, required=True, help="Baseline devmap binary")
    parser.add_argument("--b", type=Path, required=True, help="Candidate devmap binary")
    parser.add_argument("--corpus", type=Path, required=True, help="Frozen corpus directory")
    parser.add_argument(
        "--edit-file",
        default="src/status.ts",
        help="Relative path inside corpus edited for inc2 delta build",
    )
    parser.add_argument("--rounds", type=int, default=4)
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()

    order = schedule(args.rounds)
    out = args.out.resolve()
    out.mkdir(parents=True, exist_ok=True)
    binaries = {"a": args.a.resolve(), "b": args.b.resolve()}
    hashes = {arm: sha256(path) for arm, path in binaries.items()}
    if hashes["a"] == hashes["b"]:
        raise SystemExit("the two arms are the same executable")

    corpus = args.corpus.resolve()
    edit_target = corpus / args.edit_file
    if not edit_target.is_file():
        raise SystemExit(f"edit target does not exist: {edit_target}")
    original_text = edit_target.read_text(encoding="utf-8")
    edited_text = (
        original_text
        + "\nfunction __devmap_resolver_meta_bench_local(): number { return 42; }\n"
    )

    state_dir = out / ".tmp-state"
    records: list[dict] = []
    try:
        for round_index, arms in enumerate(order):
            for position, arm in enumerate(arms):
                # Reset corpus state cleanly before each arm run.
                edit_target.write_text(original_text, encoding="utf-8")
                shutil.rmtree(state_dir, ignore_errors=True)
                state_dir.mkdir(parents=True, exist_ok=True)
                env = os.environ.copy()
                env["DEVMAP_HOME"] = str(state_dir)

                # 1. Cold build (--full)
                rc, stdout, stderr, cold_wall_s, cold_rss_mib = run_with_rusage(
                    [
                        str(binaries[arm]),
                        "--json",
                        "--progress",
                        "never",
                        "build",
                        "--full",
                        str(corpus),
                    ],
                    env=env,
                )
                if rc != 0:
                    raise SystemExit(
                        f"round {round_index} arm {arm} cold build failed: {stderr[-2000:]}"
                    )
                cold_payload = json.loads(stdout.splitlines()[0])
                sidecar = find_resolver_sidecar(state_dir)
                if sidecar is None:
                    raise SystemExit(
                        f"round {round_index} arm {arm}: resolver-index.bin.zst missing after cold build"
                    )
                sidecar_bytes = sidecar.stat().st_size
                cold_query_ms, cold_queries = run_queries(binaries[arm], corpus, state_dir, env)

                # 2. Apply 1-file body edit and run incremental delta build (inc2)
                edit_target.write_text(edited_text, encoding="utf-8")
                rc, stdout, stderr, inc2_wall_s, inc2_rss_mib = run_with_rusage(
                    [
                        str(binaries[arm]),
                        "--json",
                        "--progress",
                        "never",
                        "build",
                        str(corpus),
                    ],
                    env=env,
                )
                if rc != 0:
                    raise SystemExit(
                        f"round {round_index} arm {arm} inc2 build failed: {stderr[-2000:]}"
                    )
                inc2_payload = json.loads(stdout.splitlines()[0])
                if not inc2_payload.get("delta_index_used"):
                    raise SystemExit(
                        f"round {round_index} arm {arm}: inc2 did not use delta fast path: {inc2_payload}"
                    )
                inc2_query_ms, inc2_queries = run_queries(binaries[arm], corpus, state_dir, env)

                rec = {
                    "round": round_index,
                    "position": position,
                    "arm": arm,
                    "cold_wall_s": round(cold_wall_s, 3),
                    "cold_peak_rss_mib": round(cold_rss_mib, 2),
                    "resolver_sidecar_bytes": sidecar_bytes,
                    "cold_query_ms": round(cold_query_ms, 2),
                    "inc2_wall_s": round(inc2_wall_s, 3),
                    "inc2_peak_rss_mib": round(inc2_rss_mib, 2),
                    "inc2_query_ms": round(inc2_query_ms, 2),
                    "cold_counts": {
                        "files": cold_payload["files_indexed"],
                        "symbols": cold_payload["symbols"],
                        "edges": cold_payload["edges"],
                        "unresolved_calls": cold_payload["unresolved_calls"],
                    },
                    "inc2_counts": {
                        "files": inc2_payload["files_indexed"],
                        "symbols": inc2_payload["symbols"],
                        "edges": inc2_payload["edges"],
                        "unresolved_calls": inc2_payload["unresolved_calls"],
                    },
                    "cold_queries": cold_queries,
                    "inc2_queries": inc2_queries,
                }
                records.append(rec)
                print(json.dumps(rec), flush=True)
    finally:
        edit_target.write_text(original_text, encoding="utf-8")
        shutil.rmtree(state_dir, ignore_errors=True)

    # Verify strict parity across all rounds and both arms.
    cold_signatures = {json.dumps(r["cold_counts"], sort_keys=True) for r in records}
    inc2_signatures = {json.dumps(r["inc2_counts"], sort_keys=True) for r in records}
    cold_q_sigs = {json.dumps(r["cold_queries"], sort_keys=True) for r in records}
    inc2_q_sigs = {json.dumps(r["inc2_queries"], sort_keys=True) for r in records}
    if len(cold_signatures) != 1 or len(inc2_signatures) != 1:
        raise SystemExit(
            f"arms disagreed on build counts: cold={cold_signatures} inc2={inc2_signatures}"
        )
    if len(cold_q_sigs) != 1 or len(inc2_q_sigs) != 1:
        raise SystemExit(
            f"arms disagreed on query outputs: cold={cold_q_sigs} inc2={inc2_q_sigs}"
        )

    metrics = (
        "cold_peak_rss_mib",
        "cold_wall_s",
        "inc2_peak_rss_mib",
        "inc2_wall_s",
        "resolver_sidecar_bytes",
        "cold_query_ms",
        "inc2_query_ms",
    )
    arms_summary = {
        arm: {
            metric: summarize([float(r[metric]) for r in records if r["arm"] == arm])
            for metric in metrics
        }
        for arm in ARMS
    }
    deltas = {
        metric: round(
            arms_summary["b"][metric]["median"] - arms_summary["a"][metric]["median"],
            3,
        )
        for metric in metrics
    }
    summary = {
        "binaries": {arm: {"path": str(binaries[arm]), "sha256": hashes[arm]} for arm in ARMS},
        "corpus": str(corpus),
        "edit_file": args.edit_file,
        "rounds": args.rounds,
        "schedule": [list(pair) for pair in order],
        "cold_counts": records[0]["cold_counts"],
        "inc2_counts": records[0]["inc2_counts"],
        "arms": arms_summary,
        "median_deltas_b_minus_a": deltas,
    }

    (out / "records.json").write_text(json.dumps(records, indent=2) + "\n", encoding="utf-8")
    (out / "summary.json").write_text(json.dumps(summary, indent=2) + "\n", encoding="utf-8")

    md_lines = [
        "# Resolver Metadata & `ts_export_graph` Compaction Interleaved A/B Benchmark",
        "",
        f"- **Corpus**: `GitPulse@fbfaa116e` ({records[0]['cold_counts']['files']} files, "
        f"{records[0]['cold_counts']['symbols']} symbols, {records[0]['cold_counts']['edges']} edges)",
        f"- **Schedule**: ABBA interleaved, n={args.rounds} rounds per arm",
        f"- **Edited file (`inc2`)**: `{args.edit_file}` (1-file local-helper edit, `delta_index_used: true` on all runs)",
        "- **Parity**: Identical cold counts, `inc2` counts, and query outputs across all rounds and both arms.",
        "",
        "| Metric | Arm A (baseline `06a94bd2c`) median | Arm B (candidate) median | Delta (B - A) |",
        "| --- | ---: | ---: | ---: |",
    ]
    for metric in metrics:
        a_med = arms_summary["a"][metric]["median"]
        b_med = arms_summary["b"][metric]["median"]
        d = deltas[metric]
        md_lines.append(f"| `{metric}` | {a_med} | {b_med} | {d:+.3f} |")
    (out / "summary.md").write_text("\n".join(md_lines) + "\n", encoding="utf-8")
    print(json.dumps(summary["median_deltas_b_minus_a"], indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
