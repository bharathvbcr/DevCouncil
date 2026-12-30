#!/usr/bin/env python3
"""Interleaved A/B benchmark for linked git worktree seeding in DevMap.

Compares the legacy hook seeding path (`devmap build --repo-map --seed-from <main>`)
against the default Format-3 stacked seeding path (`devmap seed --stacked --from <main>`)
across W linked worktrees (default W=3) over interleaved ABBA trials.

Measures and reports:
  - Corpus size (bytes), tracked file count, indexed source file count, nodes, edges
  - Per-file byte breakdown (main store, shared `.git/devmap/bases/`, per-worktree
    `codeintel/` and `repo_map.json`) and total fleet disk (1 main + W worktrees)
  - Wall-clock min-of-N, median, max, spread, and within-arm noise floor
  - Peak RSS (MiB) via kernel `os.wait4` (`ru_maxrss`)
  - Exact JSON query parity check (`status`, `explore`, `impact`, `ask`) between
    stacked and standalone worktrees

Usage:
    python3 benchmarks/worktree_seed_ab.py \\
        --binary rust/target/debug/devmap \\
        --repo /path/to/git-repo \\
        --worktrees 3 \\
        --rounds 4 \\
        --out /tmp/worktree-seed-ab
"""
from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import shutil
import statistics
import subprocess
import sys
import tempfile
import time

ARMS = ("legacy_hook", "stacked_hook")


def run_git(cwd: Path, args: list[str]) -> str:
    res = subprocess.run(
        ["git", *args],
        cwd=str(cwd),
        capture_output=True,
        text=True,
    )
    if res.returncode != 0:
        raise RuntimeError(
            f"git {args} in {cwd} failed ({res.returncode}): {res.stderr.strip()}"
        )
    return res.stdout


def exec_measured(cmd: list[str], env: dict[str, str]) -> tuple[int, str, str, float, int]:
    """Execute `cmd` and capture exact child peak RSS (KiB) via `os.wait4`."""
    with tempfile.TemporaryFile(mode="w+") as out_f, tempfile.TemporaryFile(mode="w+") as err_f:
        t0 = time.perf_counter()
        proc = subprocess.Popen(
            cmd,
            stdout=out_f,
            stderr=err_f,
            env=env,
        )
        _, status, rusage = os.wait4(proc.pid, 0)
        wall_s = time.perf_counter() - t0
        if os.WIFEXITED(status):
            rc = os.WEXITSTATUS(status)
        elif os.WIFSIGNALED(status):
            rc = -os.WTERMSIG(status)
        else:
            rc = 1
        out_f.seek(0)
        err_f.seek(0)
        stdout = out_f.read()
        stderr = err_f.read()
        # On Linux ru_maxrss is in KiB; on macOS it is in bytes.
        rss_kib = int(rusage.ru_maxrss // 1024) if sys.platform == "darwin" else int(rusage.ru_maxrss)
        return rc, stdout, stderr, wall_s, rss_kib


def dir_file_breakdown(root: Path) -> tuple[int, dict[str, int]]:
    """Return (total_bytes, {relative_path: bytes}) for all regular files under `root`."""
    if not root.exists():
        return 0, {}
    breakdown: dict[str, int] = {}
    total = 0
    for dirpath, _, filenames in os.walk(root):
        for name in sorted(filenames):
            full = Path(dirpath) / name
            try:
                st = full.lstat()
            except OSError:
                continue
            if not os.path.isfile(full):
                continue
            rel = str(full.relative_to(root))
            breakdown[rel] = st.st_size
            total += st.st_size
    return total, breakdown


def state_dir_of(checkout: Path) -> Path:
    for name in (".devcouncil", ".devmap"):
        cand = checkout / name
        if cand.exists():
            return cand
    return checkout / ".devmap"


def corpus_stats(repo: Path) -> dict[str, int]:
    tracked_raw = run_git(repo, ["ls-files", "-z"])
    files = [p for p in tracked_raw.split("\0") if p]
    total_bytes = 0
    for rel in files:
        full = repo / rel
        try:
            total_bytes += full.stat().st_size
        except OSError:
            pass
    return {
        "tracked_files": len(files),
        "corpus_bytes": total_bytes,
    }


def schedule(rounds: int) -> list[tuple[str, str]]:
    """ABBA interleaved schedule: each arm leads in half the rounds."""
    if rounds < 2 or rounds % 2 != 0:
        raise ValueError("--rounds must be an even integer >= 2")
    return [ARMS if r % 4 in (0, 3) else ARMS[::-1] for r in range(rounds)]


def summarize(values: list[float]) -> dict[str, float]:
    mn = min(values)
    mx = max(values)
    med = statistics.median(values)
    spread = mx - mn
    spread_pct = (spread / mn * 100.0) if mn > 0 else 0.0
    return {
        "n": len(values),
        "min": round(mn, 4),
        "median": round(med, 4),
        "max": round(mx, 4),
        "spread": round(spread, 4),
        "spread_pct": round(spread_pct, 2),
    }


def _strip_ephemeral(val):
    if isinstance(val, dict):
        return {
            k: _strip_ephemeral(v)
            for k, v in val.items()
            if k not in ("source_freshness", "freshness", "generation_id")
        }
    if isinstance(val, list):
        return [_strip_ephemeral(v) for v in val]
    return val


def normalize_status(val: dict) -> dict:
    d = _strip_ephemeral(val)
    for k in ("repository", "db_path", "stacked", "artifacts", "cache_sync", "generation_id"):
        d.pop(k, None)
    return d


def normalize_query(val: dict) -> dict:
    d = _strip_ephemeral(val)
    for k in ("repository", "incompleteness_reason", "timing_ms", "elapsed_ms"):
        d.pop(k, None)
    if isinstance(d.get("walk_incomplete"), str):
        parts = [
            p
            for p in d["walk_incomplete"].split("; ")
            if "no delta.sqlite yet" not in p
            and "stacked worktree delta has" not in p
            and "devmap build --manifest" not in p
        ]
        if parts:
            d["walk_incomplete"] = "; ".join(parts)
        else:
            d.pop("walk_incomplete", None)
    return d


def check_query_parity(
    binary: Path,
    standalone_wt: Path,
    stacked_wt: Path,
    symbol: str,
    env: dict[str, str],
) -> dict[str, bool]:
    results: dict[str, bool] = {}
    commands = [
        ("status", ["--json", "status"], True),
        ("explore", ["--json", "explore", symbol], False),
        ("impact", ["--json", "impact", symbol], False),
        ("ask", ["--json", "ask", symbol], False),
    ]
    for label, cmd_args, is_status in commands:
        a = subprocess.run(
            [str(binary), "--root", str(standalone_wt), *cmd_args],
            capture_output=True,
            text=True,
            env=env,
            check=True,
        )
        b = subprocess.run(
            [str(binary), "--root", str(stacked_wt), *cmd_args],
            capture_output=True,
            text=True,
            env=env,
            check=True,
        )
        ja = json.loads(a.stdout)
        jb = json.loads(b.stdout)
        if is_status:
            ja, jb = normalize_status(ja), normalize_status(jb)
        else:
            ja, jb = normalize_query(ja), normalize_query(jb)
        results[label] = ja == jb
    return results


def pick_sample_symbol(binary: Path, main_repo: Path, env: dict[str, str]) -> str:
    for query in ("open", "run", "build", "main"):
        res = subprocess.run(
            [str(binary), "--root", str(main_repo), "--json", "search", query],
            capture_output=True,
            text=True,
            env=env,
        )
        if res.returncode == 0:
            try:
                payload = json.loads(res.stdout)
                hits = payload.get("items") or payload.get("results") or payload.get("symbols") or []
                for hit in hits:
                    if isinstance(hit, dict):
                        name = hit.get("qualified_name") or hit.get("symbol_name") or hit.get("name")
                        if name:
                            return str(name)
            except Exception:
                pass
    return "main"


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--binary", type=Path, required=True, help="Path to devmap binary")
    parser.add_argument(
        "--repo",
        type=Path,
        required=True,
        help="Path to an indexed (or indexable) git repository to benchmark",
    )
    parser.add_argument("--worktrees", type=int, default=3, help="Number of linked worktrees")
    parser.add_argument("--rounds", type=int, default=2, help="Even number of ABBA rounds (>=2)")
    parser.add_argument("--symbol", type=str, default=None, help="Symbol name for parity checks")
    parser.add_argument("--out", type=Path, required=True, help="Output directory for JSON + summary")
    args = parser.parse_args()

    binary = args.binary.resolve()
    src_repo = args.repo.resolve()
    out_dir = args.out.resolve()
    out_dir.mkdir(parents=True, exist_ok=True)

    env = dict(os.environ)
    env["DEVMAP_NO_DAEMON"] = "1"

    order = schedule(args.rounds)

    with tempfile.TemporaryDirectory(prefix="devmap-wt-seed-ab-") as tmp:
        tmp_path = Path(tmp).resolve()
        main_repo = tmp_path / "main"
        # Create an isolated clone of the repo so the benchmark never mutates the caller's checkout.
        run_git(tmp_path, ["clone", "--local", "--no-hardlinks", str(src_repo), str(main_repo)])
        run_git(main_repo, ["config", "user.email", "bench@devcouncil.dev"])
        run_git(main_repo, ["config", "user.name", "Bench"])

        # Copy prebuilt main store if present; otherwise build it once.
        src_state = state_dir_of(src_repo)
        if (src_state / "codeintel" / "devmap.sqlite").is_file():
            shutil.copytree(src_state, main_repo / src_state.name)
        else:
            rc, _, err, _, _ = exec_measured(
                [str(binary), "--root", str(main_repo), "--json", "build", "--repo-map"],
                env,
            )
            if rc != 0:
                raise SystemExit(f"main build failed ({rc}): {err[-2000:]}")

        status_proc = subprocess.run(
            [str(binary), "--root", str(main_repo), "--json", "status"],
            capture_output=True,
            text=True,
            env=env,
            check=True,
        )
        main_status = json.loads(status_proc.stdout)
        c_stats = corpus_stats(main_repo)
        c_stats["node_count"] = main_status.get("node_count", 0)
        c_stats["edge_count"] = main_status.get("edge_count", 0)

        main_state_dir = state_dir_of(main_repo)
        main_disk_bytes, main_breakdown = dir_file_breakdown(main_state_dir)
        sample_symbol = args.symbol or pick_sample_symbol(binary, main_repo, env)

        trials: list[dict] = []
        parity_report: dict[str, bool] = {}

        for r_idx, arm_pair in enumerate(order):
            for pos, arm in enumerate(arm_pair):
                # Clean shared bases cache before each arm so base publication cost is measured fairly.
                bases_dir = main_repo / ".git" / "devmap" / "bases"
                shutil.rmtree(bases_dir, ignore_errors=True)

                wt_paths: list[Path] = []
                for w in range(args.worktrees):
                    wt = tmp_path / f"wt-r{r_idx}-{arm}-{w}"
                    branch = f"bench-r{r_idx}-{arm}-{w}"
                    run_git(main_repo, ["worktree", "add", "-b", branch, str(wt)])
                    wt_paths.append(wt.resolve())

                total_wall = 0.0
                max_rss_kib = 0
                per_wt_wall: list[float] = []
                per_wt_rss_kib: list[int] = []
                per_wt_disk: list[dict] = []

                for wt in wt_paths:
                    if arm == "legacy_hook":
                        cmd = [
                            str(binary),
                            "--root",
                            str(wt),
                            "build",
                            "--repo-map",
                            "--seed-from",
                            str(main_repo),
                        ]
                    else:
                        cmd = [
                            str(binary),
                            "--root",
                            str(wt),
                            "seed",
                            "--stacked",
                            "--from",
                            str(main_repo),
                        ]
                    rc, _, err, wall_s, rss_kib = exec_measured(cmd, env)
                    if rc != 0:
                        raise SystemExit(
                            f"round {r_idx} arm {arm} wt {wt.name} failed ({rc}): {err[-2000:]}"
                        )
                    total_wall += wall_s
                    max_rss_kib = max(max_rss_kib, rss_kib)
                    per_wt_wall.append(round(wall_s, 4))
                    per_wt_rss_kib.append(rss_kib)
                    wt_bytes, wt_files = dir_file_breakdown(state_dir_of(wt))
                    per_wt_disk.append({"bytes": wt_bytes, "files": wt_files})

                bases_bytes, bases_files = dir_file_breakdown(bases_dir)
                fleet_bytes = main_disk_bytes + bases_bytes + sum(d["bytes"] for d in per_wt_disk)

                trials.append(
                    {
                        "round": r_idx,
                        "position": pos,
                        "arm": arm,
                        "total_wall_s": round(total_wall, 4),
                        "per_wt_wall_s": per_wt_wall,
                        "peak_rss_kib": max_rss_kib,
                        "peak_rss_mib": round(max_rss_kib / 1024.0, 2),
                        "per_wt_rss_kib": per_wt_rss_kib,
                        "main_disk_bytes": main_disk_bytes,
                        "bases_disk_bytes": bases_bytes,
                        "bases_files": bases_files,
                        "worktrees_disk": per_wt_disk,
                        "fleet_disk_bytes": fleet_bytes,
                        "fleet_disk_mib": round(fleet_bytes / (1024.0 * 1024.0), 2),
                    }
                )

                # On the last round, keep one worktree per arm for parity check before cleanup.
                if r_idx == args.rounds - 1:
                    if arm == "legacy_hook":
                        keep_legacy = wt_paths[0]
                        to_remove = wt_paths[1:]
                    else:
                        keep_stacked = wt_paths[0]
                        to_remove = wt_paths[1:]
                else:
                    to_remove = wt_paths

                for wt in to_remove:
                    run_git(main_repo, ["worktree", "remove", "--force", str(wt)])

        parity_report = check_query_parity(binary, keep_legacy, keep_stacked, sample_symbol, env)
        run_git(main_repo, ["worktree", "remove", "--force", str(keep_legacy)])
        run_git(main_repo, ["worktree", "remove", "--force", str(keep_stacked)])

    by_arm = {arm: [t for t in trials if t["arm"] == arm] for arm in ARMS}
    summary_by_arm = {}
    for arm, rows in by_arm.items():
        summary_by_arm[arm] = {
            "wall_s": summarize([r["total_wall_s"] for r in rows]),
            "peak_rss_mib": summarize([r["peak_rss_mib"] for r in rows]),
            "fleet_disk_mib": summarize([r["fleet_disk_mib"] for r in rows]),
            "fleet_disk_bytes_min": min(r["fleet_disk_bytes"] for r in rows),
        }

    legacy_wall_med = summary_by_arm["legacy_hook"]["wall_s"]["median"]
    stacked_wall_med = summary_by_arm["stacked_hook"]["wall_s"]["median"]
    speedup = (legacy_wall_med / stacked_wall_med) if stacked_wall_med > 0 else 0.0

    legacy_disk = summary_by_arm["legacy_hook"]["fleet_disk_bytes_min"]
    stacked_disk = summary_by_arm["stacked_hook"]["fleet_disk_bytes_min"]
    disk_reduction_pct = (
        (legacy_disk - stacked_disk) / legacy_disk * 100.0 if legacy_disk > 0 else 0.0
    )

    noise_floor_pct = max(
        summary_by_arm["legacy_hook"]["wall_s"]["spread_pct"],
        summary_by_arm["stacked_hook"]["wall_s"]["spread_pct"],
    )

    report = {
        "corpus": c_stats,
        "worktrees": args.worktrees,
        "rounds": args.rounds,
        "sample_symbol": sample_symbol,
        "main_breakdown_bytes": main_breakdown,
        "summary": summary_by_arm,
        "comparison": {
            "wall_speedup_x": round(speedup, 2),
            "fleet_disk_reduction_pct": round(disk_reduction_pct, 2),
            "fleet_disk_saved_mib": round((legacy_disk - stacked_disk) / (1024.0 * 1024.0), 2),
            "noise_floor_pct": round(noise_floor_pct, 2),
            "stacked_peak_rss_mib_max": summary_by_arm["stacked_hook"]["peak_rss_mib"]["max"],
        },
        "query_parity": parity_report,
        "trials": trials,
    }

    report_path = out_dir / "report.json"
    report_path.write_text(json.dumps(report, indent=2) + "\n")

    lines = [
        "# Worktree Seeding A/B Benchmark Summary",
        "",
        f"- Corpus: {c_stats['tracked_files']} tracked files, "
        f"{c_stats['corpus_bytes'] / (1024.0 * 1024.0):.2f} MiB, "
        f"{c_stats['node_count']} nodes, {c_stats['edge_count']} edges",
        f"- Fleet: 1 main checkout + {args.worktrees} linked worktrees, {args.rounds} ABBA rounds",
        f"- Wall-clock speedup (median): {speedup:.2f}x "
        f"(legacy min={summary_by_arm['legacy_hook']['wall_s']['min']}s "
        f"spread={summary_by_arm['legacy_hook']['wall_s']['spread_pct']}% vs "
        f"stacked min={summary_by_arm['stacked_hook']['wall_s']['min']}s "
        f"spread={summary_by_arm['stacked_hook']['wall_s']['spread_pct']}%)",
        f"- Noise floor (max within-arm spread): {noise_floor_pct:.2f}%",
        f"- Fleet disk: {legacy_disk / (1024.0 * 1024.0):.2f} MiB -> "
        f"{stacked_disk / (1024.0 * 1024.0):.2f} MiB ({disk_reduction_pct:.2f}% reduction)",
        f"- Peak RSS (max): legacy={summary_by_arm['legacy_hook']['peak_rss_mib']['max']} MiB vs "
        f"stacked={summary_by_arm['stacked_hook']['peak_rss_mib']['max']} MiB",
        f"- Query parity ({sample_symbol}): {parity_report}",
        f"- Full JSON report: {report_path}",
    ]
    summary_text = "\n".join(lines) + "\n"
    (out_dir / "summary.txt").write_text(summary_text)
    print(summary_text)

    if not all(parity_report.values()):
        print(f"ERROR: query parity failed: {parity_report}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
