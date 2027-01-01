#!/usr/bin/env python3
"""Interleaved warm-daemon vs uncached benchmark for line-moving edits.

Measures on a frozen git archive of a repository:
  - File count (`files_indexed`)
  - Min-of-N resting warm daemon RSS (`VmRSS` after settle)
  - Peak warm daemon RSS (`VmHWM`)
  - Line-moving edit wall time (min / median / max / spread) for warm daemon
    vs uncached CLI build in interleaved ABBA order
  - A/A noise floor on identical warm-daemon line-moving edits
  - Parity verification (`files_indexed`, `symbols`, `edges` must agree)

Usage:
    python3 benchmarks/warm_daemon_line_move_ab.py \\
        --devmap rust/target/release/devmap \\
        --corpus /app/DevCouncil \\
        --edit-file rust/devmap-serve/src/warm_state.rs \\
        --rounds 6 \\
        --out /tmp/bench-devcouncil.json
"""
from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import shutil
import signal
import statistics
import subprocess
import tempfile
import time
from typing import Any


def memory_report(resting_kb: list[int], hwm_kb: int | None) -> dict[str, Any]:
    """The daemon's memory; null where the platform has no /proc to read."""
    if not resting_kb:
        return {"resting_warm_memory": None, "peak_warm_rss": None}
    low, high = min(resting_kb), max(resting_kb)
    peak = hwm_kb or high
    return {
        "resting_warm_memory": {
            "n": len(resting_kb),
            "min_mib": round(low / 1024.0, 2),
            "median_mib": round(int(statistics.median(resting_kb)) / 1024.0, 2),
            "max_mib": round(high / 1024.0, 2),
            "min_gib": round(low / (1024.0 * 1024.0), 3),
            "spread_mib": round((high - low) / 1024.0, 2),
        },
        "peak_warm_rss": {
            "hwm_mib": round(peak / 1024.0, 2),
            "hwm_gib": round(peak / (1024.0 * 1024.0), 3),
        },
    }


def read_proc_kb(pid: int, field: str) -> int | None:
    """Read a KiB field (e.g. 'VmRSS' or 'VmHWM') from /proc/<pid>/status."""
    try:
        with open(f"/proc/{pid}/status", "r", encoding="utf-8") as fh:
            for line in fh:
                if line.startswith(f"{field}:"):
                    parts = line.split()
                    if len(parts) >= 2:
                        return int(parts[1])
    except OSError:
        return None
    return None


def comment_prefix_for(path: str) -> str:
    ext = Path(path).suffix.lower()
    if ext in (".py", ".rb", ".sh", ".toml", ".yaml", ".yml"):
        return "#"
    if ext in (".sql", ".lua"):
        return "--"
    return "//"


def export_corpus(repo: Path, dest: Path) -> None:
    dest.mkdir(parents=True, exist_ok=True)
    archive = subprocess.run(
        ["git", "-C", str(repo), "archive", "HEAD"],
        check=True,
        stdout=subprocess.PIPE,
    )
    subprocess.run(
        ["tar", "-x", "-C", str(dest)],
        input=archive.stdout,
        check=True,
    )
    # Initialize a minimal git repo so .gitignore / HEAD checks behave like a checkout.
    subprocess.run(
        ["git", "-C", str(dest), "init", "-q"],
        check=True,
    )
    subprocess.run(
        ["git", "-C", str(dest), "config", "user.email", "bench@example.com"],
        check=True,
    )
    subprocess.run(
        ["git", "-C", str(dest), "config", "user.name", "Bench"],
        check=True,
    )
    subprocess.run(["git", "-C", str(dest), "add", "-A"], check=True)
    subprocess.run(
        ["git", "-C", str(dest), "commit", "-q", "-m", "frozen benchmark snapshot"],
        check=True,
    )


def apply_line_move(path: Path, original: str, seq: int) -> None:
    prefix = comment_prefix_for(str(path))
    header = "\n".join(
        f"{prefix} bench line-move seq={seq} line={i}" for i in range(1, 6)
    )
    path.write_text(f"{header}\n{original}", encoding="utf-8")


def default_socket_path(devmap_bin: Path, root: Path) -> Path:
    proc = subprocess.run(
        [str(devmap_bin), "serve", "--root", str(root), "--print-socket-path"],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        check=True,
    )
    return Path(proc.stdout.strip())


def run_build(
    devmap_bin: Path,
    root: Path,
    *,
    full: bool = False,
    no_daemon: bool = False,
) -> tuple[float, dict]:
    cmd = [
        str(devmap_bin),
        "build",
        str(root),
        "--root",
        str(root),
        "--json",
        "--progress",
        "never",
    ]
    if full:
        cmd.append("--full")
    if no_daemon:
        cmd.append("--no-daemon")
    env = os.environ.copy()
    if no_daemon:
        env["DEVMAP_NO_DAEMON"] = "1"
    else:
        env.pop("DEVMAP_NO_DAEMON", None)
    t0 = time.perf_counter()
    proc = subprocess.run(
        cmd,
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    elapsed = time.perf_counter() - t0
    if proc.returncode != 0:
        raise RuntimeError(
            f"devmap build failed ({proc.returncode}): {' '.join(cmd)}\n"
            f"stdout: {proc.stdout}\nstderr: {proc.stderr}"
        )
    payload = json.loads(proc.stdout)
    return elapsed, payload


def start_daemon(
    devmap_bin: Path,
    root: Path,
    ipc_path: Path,
) -> subprocess.Popen:
    env = os.environ.copy()
    env.pop("DEVMAP_NO_DAEMON", None)
    cmd = [
        str(devmap_bin),
        "serve",
        str(root),
        "--root",
        str(root),
        "--allow-ipc-build",
        "--progress",
        "never",
    ]
    proc = subprocess.Popen(
        cmd,
        env=env,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
    )
    deadline = time.monotonic() + 30.0
    while time.monotonic() < deadline:
        if ipc_path.exists():
            return proc
        if proc.poll() is not None:
            err = proc.stderr.read().decode("utf-8", errors="replace") if proc.stderr else ""
            raise RuntimeError(f"devmap serve exited prematurely ({proc.returncode}): {err}")
        time.sleep(0.05)
    proc.terminate()
    raise TimeoutError(f"timed out waiting for daemon IPC socket at {ipc_path}")


def stop_daemon(proc: subprocess.Popen) -> None:
    if proc.poll() is not None:
        return
    try:
        proc.send_signal(signal.SIGTERM)
        proc.wait(timeout=10)
    except Exception:
        proc.kill()
        proc.wait(timeout=5)


def extract_stage_timings(payload: dict) -> dict[str, float]:
    """Extract top-level, nested persist sub-stages, and hidden post-stage overhead."""
    timings = payload.get("timings") or {}
    total = float(timings.get("total_seconds") or 0.0)
    stages = timings.get("stages") or []
    out: dict[str, float] = {"total_seconds": total}
    top_sum = 0.0
    for st in stages:
        name = st.get("stage")
        secs = float(st.get("seconds") or 0.0)
        if name:
            out[name] = secs
            top_sum += secs
        for sub in st.get("sub") or []:
            sub_name = sub.get("stage")
            sub_secs = float(sub.get("seconds") or 0.0)
            if sub_name:
                out[sub_name] = sub_secs
    out["hidden_post_stage_overhead"] = max(0.0, total - top_sum)
    return out


def summarize(values: list[float]) -> dict:
    lo = min(values)
    hi = max(values)
    med = statistics.median(values)
    return {
        "n": len(values),
        "min": round(lo, 4),
        "median": round(med, 4),
        "max": round(hi, 4),
        "spread": round(hi - lo, 4),
        "spread_pct": round(((hi - lo) / med * 100.0) if med > 0 else 0.0, 2),
    }


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--devmap", type=Path, required=True, help="Path to devmap binary")
    parser.add_argument("--corpus", type=Path, required=True, help="Path to git repository")
    parser.add_argument("--edit-file", type=str, required=True, help="Repo-relative path for line-moving edit")
    parser.add_argument("--rounds", type=int, default=6, help="Even number of interleaved rounds (default 6)")
    parser.add_argument("--noise-rounds", type=int, default=4, help="Even number of A/A noise floor rounds (default 4)")
    parser.add_argument("--out", type=Path, default=None, help="Optional JSON output path")
    args = parser.parse_args()

    if args.rounds < 2 or args.rounds % 2 != 0:
        raise SystemExit("--rounds must be an even integer >= 2")
    if args.noise_rounds < 2 or args.noise_rounds % 2 != 0:
        raise SystemExit("--noise-rounds must be an even integer >= 2")

    devmap_bin = args.devmap.resolve()
    corpus_repo = args.corpus.resolve()
    corpus_name = corpus_repo.name

    work = Path(tempfile.mkdtemp(prefix=f"devmap-warm-bench-{corpus_name}-"))
    daemon_proc: subprocess.Popen | None = None
    try:
        warm_root = work / "warm_repo"
        uncached_root = work / "uncached_repo"
        export_corpus(corpus_repo, warm_root)
        shutil.copytree(warm_root, uncached_root, symlinks=True)

        warm_edit_path = warm_root / args.edit_file
        uncached_edit_path = uncached_root / args.edit_file
        if not warm_edit_path.is_file():
            raise SystemExit(f"edit file not found in archive: {args.edit_file}")
        original_content = warm_edit_path.read_text(encoding="utf-8")

        ipc_path = default_socket_path(devmap_bin, warm_root)

        # 1. Cold build for uncached arm.
        print(f"[{corpus_name}] cold build (uncached)...", file=os.sys.stderr, flush=True)
        uncached_cold_s, uncached_cold_json = run_build(
            devmap_bin, uncached_root, full=True, no_daemon=True
        )
        print(
            f"[{corpus_name}] uncached cold: {uncached_cold_s:.2f}s ({uncached_cold_json['files_indexed']} files)",
            file=os.sys.stderr,
            flush=True,
        )

        # 2. Start warm daemon and run initial cold build through it to populate
        #    the warm in-memory state.
        print(f"[{corpus_name}] starting warm daemon + warm-up build...", file=os.sys.stderr, flush=True)
        daemon_proc = start_daemon(devmap_bin, warm_root, ipc_path)
        warm_cold_s, warm_cold_json = run_build(
            devmap_bin, warm_root, full=True, no_daemon=False
        )
        time.sleep(0.25)
        rss_init = read_proc_kb(daemon_proc.pid, "VmRSS")
        hwm_init = read_proc_kb(daemon_proc.pid, "VmHWM")
        print(
            f"[{corpus_name}] warm cold: {warm_cold_s:.2f}s, VmRSS={rss_init} KiB, VmHWM={hwm_init} KiB",
            file=os.sys.stderr,
            flush=True,
        )

        files_indexed = int(warm_cold_json["files_indexed"])
        if int(uncached_cold_json["files_indexed"]) != files_indexed:
            raise RuntimeError("cold file counts diverged between arms")

        resting_rss_kb_samples: list[int] = []
        rss_after_cold = read_proc_kb(daemon_proc.pid, "VmRSS")
        if rss_after_cold is not None:
            resting_rss_kb_samples.append(rss_after_cold)

        warm_times: list[float] = []
        warm_stage_samples: dict[str, list[float]] = {}
        uncached_times: list[float] = []

        # 3. Interleaved ABBA rounds on line-moving edits.
        seq = 1
        for r in range(args.rounds):
            order = ("warm", "uncached") if r % 4 in (0, 3) else ("uncached", "warm")
            round_results: dict[str, dict] = {}
            for arm in order:
                if arm == "warm":
                    apply_line_move(warm_edit_path, original_content, seq)
                    dt, payload = run_build(
                        devmap_bin, warm_root, full=False, no_daemon=False
                    )
                    if not payload.get("warm_daemon") or not payload.get("warm_cache_hit"):
                        raise RuntimeError(f"expected warm cache hit, got: {payload}")
                    if not payload.get("delta_resolution"):
                        raise RuntimeError(f"expected delta_resolution=true, got: {payload}")
                    warm_times.append(dt)
                    for k, v in extract_stage_timings(payload).items():
                        warm_stage_samples.setdefault(k, []).append(v)
                    round_results["warm"] = payload
                    time.sleep(0.15)
                    rss = read_proc_kb(daemon_proc.pid, "VmRSS")
                    if rss is not None:
                        resting_rss_kb_samples.append(rss)
                else:
                    apply_line_move(uncached_edit_path, original_content, seq)
                    dt, payload = run_build(
                        devmap_bin, uncached_root, full=False, no_daemon=True
                    )
                    uncached_times.append(dt)
                    round_results["uncached"] = payload

            # Parity check on every round.
            for key in ("files_indexed", "symbols", "edges"):
                if round_results["warm"][key] != round_results["uncached"][key]:
                    raise RuntimeError(
                        f"round {r} parity mismatch on {key}: "
                        f"warm={round_results['warm'][key]} vs uncached={round_results['uncached'][key]}"
                    )
            seq += 1

        # 4. A/A noise floor on identical warm-daemon line-moving edits.
        aa_arm1: list[float] = []
        aa_arm2: list[float] = []
        for r in range(args.noise_rounds):
            apply_line_move(warm_edit_path, original_content, seq)
            dt1, _ = run_build(
                devmap_bin, warm_root, full=False, no_daemon=False
            )
            seq += 1
            apply_line_move(warm_edit_path, original_content, seq)
            dt2, _ = run_build(
                devmap_bin, warm_root, full=False, no_daemon=False
            )
            seq += 1
            if r % 2 == 0:
                aa_arm1.append(dt1)
                aa_arm2.append(dt2)
            else:
                aa_arm1.append(dt2)
                aa_arm2.append(dt1)
            rss = read_proc_kb(daemon_proc.pid, "VmRSS")
            if rss is not None:
                resting_rss_kb_samples.append(rss)

        memory = memory_report(
            resting_rss_kb_samples, read_proc_kb(daemon_proc.pid, "VmHWM")
        )

        aa_med1 = statistics.median(aa_arm1)
        aa_med2 = statistics.median(aa_arm2)
        aa_diff_s = abs(aa_med1 - aa_med2)
        aa_mean = (aa_med1 + aa_med2) / 2.0
        noise_floor_pct = (aa_diff_s / aa_mean * 100.0) if aa_mean > 0 else 0.0

        warm_summary = summarize(warm_times)
        warm_stage_summary = {
            stage: summarize(vals) for stage, vals in sorted(warm_stage_samples.items())
        }
        uncached_summary = summarize(uncached_times)
        speedup_min = uncached_summary["min"] / warm_summary["min"] if warm_summary["min"] > 0 else 0.0
        speedup_med = uncached_summary["median"] / warm_summary["median"] if warm_summary["median"] > 0 else 0.0

        report = {
            "corpus": corpus_name,
            "edit_file": args.edit_file,
            "files_indexed": files_indexed,
            "rounds": args.rounds,
            "noise_rounds": args.noise_rounds,
            "cold_build_seconds": {
                "warm_daemon": round(warm_cold_s, 4),
                "uncached": round(uncached_cold_s, 4),
            },
            **memory,
            "line_moving_edit_seconds": {
                "warm_daemon": warm_summary,
                "uncached": uncached_summary,
                "speedup_min": round(speedup_min, 2),
                "speedup_median": round(speedup_med, 2),
            },
            "warm_daemon_stage_seconds": warm_stage_summary,
            "noise_floor": {
                "aa_diff_ms": round(aa_diff_s * 1000.0, 2),
                "aa_diff_pct": round(noise_floor_pct, 2),
                "arm1_median_s": round(aa_med1, 4),
                "arm2_median_s": round(aa_med2, 4),
            },
        }

        if args.out is not None:
            args.out.parent.mkdir(parents=True, exist_ok=True)
            args.out.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")

        print(json.dumps(report, indent=2))
        return 0
    finally:
        if daemon_proc is not None:
            stop_daemon(daemon_proc)
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())
