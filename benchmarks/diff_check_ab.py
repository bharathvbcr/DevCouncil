#!/usr/bin/env python3
"""Interleaved ABBA A/B benchmark for `devmap diff-check`.

Measures repeated interleaved runs of two DevMap executables (`--a` baseline,
`--b` candidate) across commit ranges (default: `HEAD~5`, `HEAD~6`, `HEAD~10`
to `HEAD`), recording:

  - corpus size (indexed files and store bytes)
  - checked file count (`files_total`, `files_checked`, `files_skipped_non_source`)
  - wall-clock min-of-N with spread (`min`, `median`, `max`, `spread`)
  - peak RSS in MiB (via `os.wait4`)
  - git process spawn count and subcommand breakdown (via a counting `git` wrapper)
  - reference baseline comparison (16.994s, 23.057s, 53.279s on DevCouncil aa5cb13e4)

Every sample asserts exact `DiffCheckReport` JSON parity between arms and across
rounds: a faster answer that disagrees with baseline is rejected.

Example:
    python3 benchmarks/diff_check_ab.py \
        --a /tmp/devmap-base --b rust/target/release/devmap \
        --repo /app/DevCouncil --rounds 6 --out /tmp/diff_check_ab_out
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import selectors
import shutil
import sqlite3
import statistics
import subprocess
import time

ARMS = ("a", "b")
DEFAULT_RANGES = ("HEAD~5", "HEAD~6", "HEAD~10")
REFERENCE_BASELINES_S = {
    "HEAD~5": 16.994,
    "HEAD~6": 23.057,
    "HEAD~10": 53.279,
}


def sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for block in iter(lambda: handle.read(1 << 20), b""):
            digest.update(block)
    return digest.hexdigest()


def schedule(rounds: int) -> list[tuple[str, str]]:
    """ABBA: each arm leads in exactly half the rounds, and in each half-block."""
    if rounds < 2 or rounds % 2:
        raise ValueError("rounds must be an even integer >= 2")
    return [ARMS if r % 4 in (0, 3) else ARMS[::-1] for r in range(rounds)]


def summarize(values: list[float]) -> dict[str, float | int]:
    lo = min(values)
    hi = max(values)
    return {
        "n": len(values),
        "min": lo,
        "median": statistics.median(values),
        "max": hi,
        "spread": hi - lo,
    }


def rss_kib_from_rusage(ru_maxrss: int) -> float:
    """Convert wait4 ru_maxrss to KiB (bytes on macOS, KiB on Linux)."""
    if platform.system() == "Darwin":
        return ru_maxrss / 1024.0
    return float(ru_maxrss)


def real_git() -> str:
    for directory in os.environ["PATH"].split(os.pathsep):
        candidate = Path(directory) / "git"
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return str(candidate)
    raise SystemExit("git is not on PATH")


def counting_path(scratch: Path) -> tuple[Path, str]:
    bin_dir = scratch / "bin"
    bin_dir.mkdir(parents=True, exist_ok=True)
    log = scratch / "spawns.log"
    script = bin_dir / "git"
    script.write_text(
        f"#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{log}'\nexec '{real_git()}' \"$@\"\n"
    )
    script.chmod(0o755)
    return log, f"{bin_dir}{os.pathsep}{os.environ['PATH']}"


def subcommand(line: str) -> str:
    words = iter(line.split())
    for word in words:
        if word in ("-c", "-C"):
            next(words, None)
        elif not word.startswith("-"):
            return word
    return ""


def run_measured(
    cmd: list[str], cwd: Path, env: dict[str, str]
) -> tuple[float, float, bytes, bytes, int]:
    """Run cmd as a child process, returning (wall_s, peak_rss_mib, stdout, stderr, rc)."""
    t0 = time.perf_counter()
    proc = subprocess.Popen(
        cmd,
        cwd=str(cwd),
        env=env,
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
    wall_s = time.perf_counter() - t0
    rc = os.waitstatus_to_exitcode(status)
    proc.returncode = rc
    peak_rss_mib = rss_kib_from_rusage(rusage.ru_maxrss) / 1024.0
    return wall_s, peak_rss_mib, b"".join(stdout_chunks), b"".join(stderr_chunks), rc


def inspect_corpus(db: Path) -> dict[str, int]:
    """Return indexed file count and SQLite store size in bytes."""
    db_bytes = db.stat().st_size
    conn = sqlite3.connect(f"file:{db}?mode=ro", uri=True)
    try:
        gen_row = conn.execute("SELECT MAX(id) FROM generations").fetchone()
        gen_id = gen_row[0] if gen_row else None
        indexed_files = 0
        if gen_id is not None:
            indexed_files = conn.execute(
                """
                SELECT COUNT(*)
                  FROM file_rows
                 WHERE valid_from <= ? AND (valid_to IS NULL OR ? < valid_to)
                """,
                (gen_id, gen_id),
            ).fetchone()[0]
    finally:
        conn.close()
    return {"indexed_files": int(indexed_files), "db_bytes": int(db_bytes)}


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--a", type=Path, required=True, help="Baseline devmap binary")
    parser.add_argument("--b", type=Path, required=True, help="Candidate devmap binary")
    parser.add_argument("--repo", type=Path, required=True, help="Git repository to benchmark")
    parser.add_argument(
        "--since",
        action="append",
        dest="ranges",
        help="Base revision(s) to compare against HEAD (repeatable; defaults to HEAD~5, HEAD~6, HEAD~10)",
    )
    parser.add_argument(
        "--rounds",
        type=int,
        default=6,
        help="Even number of interleaved ABBA rounds per range (default: 6)",
    )
    parser.add_argument(
        "--db",
        type=Path,
        help="Optional prebuilt devmap.sqlite store to reuse for both arms",
    )
    parser.add_argument("--out", type=Path, required=True, help="Output directory for JSON results")
    args = parser.parse_args()

    ranges = tuple(args.ranges) if args.ranges else DEFAULT_RANGES
    order = schedule(args.rounds)
    out = args.out.resolve()
    out.mkdir(parents=True, exist_ok=False)

    binaries = {"a": args.a.resolve(), "b": args.b.resolve()}
    hashes = {arm: sha256(path) for arm, path in binaries.items()}
    if hashes["a"] == hashes["b"]:
        raise SystemExit("the two arms are the same executable")

    repo = args.repo.resolve()
    scratch = out / "scratch"
    log, path_env = counting_path(scratch)
    env = {**os.environ, "PATH": path_env, "GIT_CONFIG_GLOBAL": "/dev/null"}

    git_bin = real_git()
    resolved_ranges: list[tuple[str, str]] = []
    for ref in ranges:
        sha = subprocess.run(
            [git_bin, "-C", str(repo), "rev-parse", "--verify", f"{ref}^{{commit}}"],
            capture_output=True,
            text=True,
            check=True,
        ).stdout.strip()
        resolved_ranges.append((ref, sha))

    dbs: dict[str, Path] = {}
    if args.db is not None:
        shared_db = args.db.resolve()
        if not shared_db.is_file():
            raise SystemExit(f"--db does not exist: {shared_db}")
        for arm in ARMS:
            dbs[arm] = shared_db
    else:
        for arm in ARMS:
            db_path = scratch / f"store-{arm}" / "devmap.sqlite"
            db_path.parent.mkdir(parents=True, exist_ok=True)
            done = subprocess.run(
                [
                    str(binaries[arm]),
                    "--db",
                    str(db_path),
                    "--progress",
                    "never",
                    "build",
                    "--full",
                    str(repo),
                ],
                capture_output=True,
                env=env,
            )
            if done.returncode != 0:
                raise SystemExit(
                    f"arm {arm} could not index {repo}: {done.stderr.decode(errors='replace')[-2000:]}"
                )
            dbs[arm] = db_path

    corpus = {arm: inspect_corpus(dbs[arm]) for arm in ARMS}
    records: list[dict] = []
    answers: dict[str, set[str]] = {ref: set() for ref, _ in resolved_ranges}
    range_counts: dict[str, dict[str, int]] = {}

    for ref, since_sha in resolved_ranges:
        for round_index, arms in enumerate(order):
            for position, arm in enumerate(arms):
                log.unlink(missing_ok=True)
                load = os.getloadavg()
                cmd = [
                    str(binaries[arm]),
                    "--db",
                    str(dbs[arm]),
                    "--root",
                    str(repo),
                    "--json",
                    "--progress",
                    "never",
                    "diff-check",
                    "--since",
                    since_sha,
                ]
                wall_s, peak_rss_mib, stdout, stderr, rc = run_measured(cmd, repo, env)
                if rc not in (0, 1):
                    raise SystemExit(
                        f"range {ref} round {round_index} arm {arm} failed (rc={rc}): "
                        f"{stderr.decode(errors='replace')[-2000:]}"
                    )
                report = json.loads(stdout)
                comparable = dict(report)
                if isinstance(comparable.get("repository"), dict):
                    repo_meta = dict(comparable["repository"])
                    if "store" in repo_meta:
                        repo_meta["store"] = "<store>"
                    comparable["repository"] = repo_meta
                if isinstance(comparable.get("source_freshness"), dict):
                    fresh = dict(comparable["source_freshness"])
                    fresh.pop("verified_age_ms", None)
                    comparable["source_freshness"] = fresh
                canonical = json.dumps(comparable, sort_keys=True)
                answers[ref].add(canonical)
                range_counts[ref] = {
                    "files_total": int(report.get("files_total", 0)),
                    "files_checked": int(report.get("files_checked", 0)),
                    "files_skipped_non_source": int(report.get("files_skipped_non_source", 0)),
                }
                spawned = (
                    [subcommand(line) for line in log.read_text().splitlines()]
                    if log.exists()
                    else []
                )
                rec = {
                    "range": f"{ref}..HEAD",
                    "since_ref": ref,
                    "since_sha": since_sha,
                    "round": round_index,
                    "position": position,
                    "arm": arm,
                    "load": load,
                    "wall_s": wall_s,
                    "peak_rss_mib": peak_rss_mib,
                    "git_spawns": len(spawned),
                    "git_spawns_by_subcommand": {
                        s: spawned.count(s) for s in sorted(set(spawned))
                    },
                    "complete": bool(report.get("complete", False)),
                    "findings": len(report.get("findings", [])),
                    "degraded": len(report.get("degraded", [])),
                    **range_counts[ref],
                }
                records.append(rec)
                print(json.dumps(rec), flush=True)

    for ref, seen in answers.items():
        if len(seen) != 1:
            raise SystemExit(f"{ref}..HEAD: arms or rounds disagreed on DiffCheckReport JSON")
    if {arm: sha256(path) for arm, path in binaries.items()} != hashes:
        raise SystemExit("an executable changed during the A/B; timings invalid")

    range_summaries: dict[str, dict] = {}
    for ref, since_sha in resolved_ranges:
        per_arm: dict[str, dict] = {}
        for arm in ARMS:
            arm_recs = [r for r in records if r["since_ref"] == ref and r["arm"] == arm]
            per_arm[arm] = {
                "wall_s": summarize([r["wall_s"] for r in arm_recs]),
                "peak_rss_mib": summarize([r["peak_rss_mib"] for r in arm_recs]),
                "git_spawns": summarize([float(r["git_spawns"]) for r in arm_recs]),
            }
        a_min = per_arm["a"]["wall_s"]["min"]
        b_min = per_arm["b"]["wall_s"]["min"]
        a_med = per_arm["a"]["wall_s"]["median"]
        b_med = per_arm["b"]["wall_s"]["median"]
        range_summaries[f"{ref}..HEAD"] = {
            "since_ref": ref,
            "since_sha": since_sha,
            **range_counts[ref],
            "reference_baseline_s": REFERENCE_BASELINES_S.get(ref),
            "arms": per_arm,
            "speedup_min": (a_min / b_min) if b_min > 0 else None,
            "speedup_median": (a_med / b_med) if b_med > 0 else None,
        }

    summary = {
        "binaries": {
            arm: {"path": str(binaries[arm]), "sha256": hashes[arm]} for arm in ARMS
        },
        "repo": str(repo),
        "corpus": corpus,
        "rounds": args.rounds,
        "schedule": [list(a) for a in order],
        "ranges": range_summaries,
        "load_1m_range": [
            min(r["load"][0] for r in records),
            max(r["load"][0] for r in records),
        ],
    }
    (out / "records.json").write_text(json.dumps(records, indent=2) + "\n")
    (out / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")
    shutil.rmtree(scratch, ignore_errors=True)
    print(json.dumps(summary["ranges"], indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
