#!/usr/bin/env python3
"""Interleaved min-of-N stage timings for every peer that runs locally.

Each repetition gives every tool one whole cycle on its own fresh clone and
private state: cold index, unchanged refresh, one-file edit, restore, symbol
search, callers, and warm MCP search. Tool order rotates between repetitions
and alternate repetitions run it backwards, so drift does not favour one tool.

A sample counts only when its answer is right: a search must return the
definition, a caller query at least one true caller, and an edit's new symbol
must be found afterwards. Whether it is gone again after the restore is recorded too.
A sample that fails its check stays in samples.json with its reason and is left
out of summary.json.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import re
import shutil
import signal
import statistics
import subprocess
import threading
import time
from pathlib import Path
from typing import Callable

from competition_bench import (
    Adapter,
    BenchError,
    MCP,
    Recorder,
    bench_env,
    callers_projection,
    clone_revision,
    measure_directory_bytes,
    save,
    search_projection,
    unwrap,
    validate_custom_peers,
)
from map_bench import binary_identity

# A step that fails in any of these ways yields an unverified row, not a crash.
STEP_ERRORS = (BenchError, OSError, ValueError, KeyError, TypeError, IndexError, AttributeError)
PROBE_SYMBOL = "parity_probe_symbol"
PROBE_SOURCE = {
    "python": "\n\ndef {name}():\n    return 1\n",
    "go": "\n\nfunc {name}() int {{\n\treturn 1\n}}\n",
    "rust": "\n\npub fn {name}() -> i32 {{\n    1\n}}\n",
    "typescript": "\n\nexport function {name}(): number {{\n  return 1;\n}}\n",
}
STAGE_UNITS = {"cold": "s", "refresh": "s", "edit": "ms", "query_search": "ms", "callers": "ms", "mcp_search": "ms"}
WARM_CALLS = 5
# These have no incremental path: one index command, always from scratch.
FULL_REBUILD = {"codeql", "scip"}
# These answer from a resident daemon, whose first caller query can include starting a
# language server. That query asks about another function and is reported apart.
DAEMONS = {"cbm", "gortex"}
CORPUS_TIERS = ("small", "large")
STORE_SCHEMA_RE = re.compile(r"\bstore schema (\d+)\b", re.IGNORECASE)


def extract_devmap_store_schema(version: str | None) -> int | None:
    """Parse integer store schema version from a DevMap --version banner."""
    if not isinstance(version, str):
        return None
    match = STORE_SCHEMA_RE.search(version)
    return int(match.group(1)) if match else None


def resolve_devmap_store_schema(tools: dict[str, dict], binaries_seen: dict[str, dict]) -> int | None:
    """Extract DevMap's store schema from its tool version or probed binary version."""
    devmap_tool = tools.get("devmap")
    if isinstance(devmap_tool, dict):
        parsed = extract_devmap_store_schema(devmap_tool.get("version"))
        if parsed is not None:
            return parsed
    devmap_bins = binaries_seen.get("devmap")
    if isinstance(devmap_bins, dict):
        for identity in devmap_bins.values():
            if isinstance(identity, dict):
                parsed = extract_devmap_store_schema(identity.get("version"))
                if parsed is not None:
                    return parsed
    return None


def rotated_orders(tools: list[str], reps: int) -> list[list[str]]:
    """Spread start positions over the repetitions and reverse every other one."""
    if not tools or reps < 1:
        raise BenchError("at least one tool and one repetition are required")
    orders = []
    for rep in range(reps):
        shift = rep * len(tools) // reps
        order = tools[shift:] + tools[:shift]
        orders.append(order[::-1] if rep % 2 else order)
    return orders


def cpu_busy(interval: float = 1.0) -> float:
    """Fraction of CPU time spent busy over `interval`, from /proc/stat."""
    def read() -> tuple[int, int]:
        fields = [int(v) for v in Path("/proc/stat").read_text().splitlines()[0].split()[1:9]]
        return sum(fields), fields[3] + fields[4]
    total0, idle0 = read()
    time.sleep(interval)
    total1, idle1 = read()
    return 1.0 - (idle1 - idle0) / max(1, total1 - total0)


def wait_for_quiet(limit: float, timeout: float = 180.0, busy_fn: Callable[[], float] = cpu_busy) -> tuple[bool, float]:
    deadline = time.monotonic() + timeout
    while True:
        busy = busy_fn()
        if busy <= limit:
            return True, busy
        if time.monotonic() >= deadline:
            return False, busy


class TreeRss:
    """Peak summed RSS of every process whose environment names `marker`.

    A daemon leaves the process tree of the command that started it, but keeps
    the private state path it was given.
    """

    def __init__(self, marker: Path, interval: float = 0.05):
        self.marker, self.interval = os.fsencode(str(marker)) + b"/", interval
        self.peak_kib = 0
        self._stop = threading.Event()
        self._thread = threading.Thread(target=self._run, daemon=True)

    def pids(self) -> list[int]:
        found = []
        for entry in os.scandir("/proc"):
            if entry.name.isdigit() and int(entry.name) != os.getpid():
                try:
                    if self.marker in Path(entry.path, "environ").read_bytes():
                        found.append(int(entry.name))
                except OSError:
                    continue
        return found

    def _sample(self) -> int:
        total = 0
        for pid in self.pids():
            try:
                for line in Path(f"/proc/{pid}/status").read_text().splitlines():
                    if line.startswith("VmRSS:"):
                        total += int(line.split()[1])
            except OSError:
                continue
        return total

    def reap(self) -> None:
        """Stop background servers a tool left running on this private state."""
        for pid in self.pids():
            try:
                os.kill(pid, signal.SIGKILL)
            except ProcessLookupError:
                continue

    def _run(self) -> None:
        while not self._stop.is_set():
            self.peak_kib = max(self.peak_kib, self._sample())
            self._stop.wait(self.interval)

    def __enter__(self) -> "TreeRss":
        self._thread.start()
        return self

    def __exit__(self, *_exc: object) -> None:
        self._stop.set()
        self._thread.join()


class Cycle:
    """One tool's full cycle on one fresh clone."""

    def __init__(self, recorder: Recorder, adapter: Adapter, env: dict, repo: dict, base: dict, timeout: float):
        self.recorder, self.adapter, self.env, self.repo = recorder, adapter, env, repo
        self.base, self.timeout = base, timeout
        self.label = f"{repo['name']}-{adapter.tool}-r{base['rep']}"
        self.samples: list[dict] = []

    def add(self, stage: str, wall_ms: float | None, verified: bool, **extra: object) -> dict:
        row = {**self.base, "stage": stage, "wall_ms": wall_ms, "verified": verified, **extra}
        self.samples.append(row)
        return row

    def index(self, stage: str, cold: bool = False) -> dict:
        # Aider has no index command: rendering the map fills its tag cache.
        argv = self.adapter.search("") if self.adapter.tool == "aider" else self.adapter.build(cold)
        if argv is None:
            return self.add(stage, None, False, not_applicable="no index step")
        record = self.recorder.command(f"{self.label}-{stage}", argv, self.adapter.root, self.env, timeout=self.timeout)
        return self.add(stage, record["wall_ms"], record["ok"],
                        **({} if record["ok"] else {"error": f"exit {record['exit_code']}; see {record['stderr']}"}))

    def lookup(self, symbol: str, label: str) -> tuple[float | None, set[tuple[str, str]]]:
        """Definitions of `symbol`: over the CLI, or MCP for a tool with no CLI search."""
        adapter, label = self.adapter, f"{self.label}-{label}"
        if adapter.has_custom_search_pipeline():
            result = adapter.execute_search_pipeline(symbol, self.recorder, label, self.env)
            if not result.get("ok"):
                raise BenchError(str(result.get("error", "search pipeline failed")))
            wall, native = float(result["wall_ms"]), result["payload"]
        elif adapter.custom_spec is not None or adapter.capabilities.cli_search:
            record = self.recorder.command(label, adapter.search(symbol), adapter.root, self.env, timeout=self.timeout)
            wall, native = record["wall_ms"], self.recorder.read_output(record, adapter.tool)
        else:
            call = adapter.search_call(symbol)
            if call is None:
                raise BenchError("no symbol search")
            session = self.open_mcp()
            try:
                wall, native = None, unwrap(session.call(*call))
            finally:
                session.close()
        rows, _ = search_projection(adapter.tool, native, custom_spec=adapter.custom_spec)
        return wall, {(path, name.rsplit(".", 1)[-1]) for path, name in rows}

    def open_mcp(self) -> MCP:
        session = MCP(self.adapter.server(), self.adapter.root, self.env, self.adapter.state / "mcp.stderr")
        try:
            session.initialize()
        except BaseException:
            session.close()
            raise
        return session

    def checked(self, stage: str, step: Callable[[], None]) -> None:
        try:
            step()
        except STEP_ERRORS as exc:
            self.add(stage, None, False, error=str(exc)[-300:])

    def search(self) -> None:
        if self.adapter.tool == "scip":
            self.add("query_search", None, False, not_applicable="an index format with no query command")
            return
        wall, rows = self.lookup(self.repo["query_symbol"], "search")
        found = (self.repo["query_file"], self.repo["query_symbol"]) in rows
        if wall is None:
            self.add("query_search", None, False, not_applicable="no CLI symbol search")
        else:
            self.add("query_search", wall, found, **({} if found else {"error": f"definition not returned: {sorted(rows)[:3]}"}))

    def callers(self) -> None:
        adapter, symbol, first = self.adapter, self.repo["query_symbol"], {}
        if adapter.tool == "scip":
            self.add("callers", None, False, not_applicable="an index format with no query command")
            return
        if adapter.has_custom_callers_pipeline():
            result = adapter.execute_callers_pipeline(symbol, self.recorder, f"{self.label}-callers", self.env)
            if not result.get("ok"):
                raise BenchError(str(result.get("error", "callers pipeline failed")))
            wall, native = float(result["wall_ms"]), result["payload"]
        else:
            argv = adapter.callers(symbol)
            if argv is None:
                self.add("callers", None, False, not_applicable="no CLI caller query")
                return
            if adapter.tool in DAEMONS and self.repo.get("warmup_symbol"):
                warmup = self.recorder.command(f"{self.label}-callers-first", adapter.callers(self.repo["warmup_symbol"]),
                                               adapter.root, self.env, timeout=self.timeout)
                first = {"first_query_ms": warmup["wall_ms"]}
            record = self.recorder.command(f"{self.label}-callers", argv, adapter.root, self.env, timeout=self.timeout)
            wall, native = record["wall_ms"], self.recorder.read_output(record, adapter.tool)
        rows, _, _ = callers_projection(adapter.tool, symbol, native, custom_spec=adapter.custom_spec,
                                        files=adapter.source_files(), root=adapter.root)
        found = bool(rows & {tuple(row) for row in self.repo["query_callers"]})
        self.add("callers", wall, found, **first, **({} if found else {"error": f"no true caller returned: {sorted(rows)[:3]}"}))

    def mcp_search(self) -> None:
        call = self.adapter.search_call(self.repo["query_symbol"])
        if call is None or self.adapter.server() is None:
            self.add("mcp_search", None, False, not_applicable="no MCP symbol search")
            return
        session = self.open_mcp()
        try:
            session.call(*call)
            walls = []
            for _ in range(WARM_CALLS):
                begin = time.perf_counter()
                native = session.call(*call)
                walls.append((time.perf_counter() - begin) * 1000)
        finally:
            session.close()
        rows, _ = search_projection(self.adapter.tool, unwrap(native), custom_spec=self.adapter.custom_spec)
        found = (self.repo["query_file"], self.repo["query_symbol"]) in {
            (path, name.rsplit(".", 1)[-1]) for path, name in rows}
        self.add("mcp_search", statistics.median(walls), found, calls_ms=walls)

    def edit(self) -> None:
        probe = self.adapter.root / self.repo["probe_file"]
        original = probe.read_bytes()
        expected = (self.repo["probe_file"], PROBE_SYMBOL)
        try:
            probe.write_bytes(original + PROBE_SOURCE[self.repo["language"]].format(name=PROBE_SYMBOL).encode())
            row = self.index("edit")
            if row.get("not_applicable"):
                return
            built, row["verified"] = row["verified"], False
            try:
                visible = expected in self.lookup(PROBE_SYMBOL, "check-edit")[1]
            except STEP_ERRORS as exc:
                visible, row["error"] = False, str(exc)[-300:]
        finally:
            probe.write_bytes(original)
        restored = self.index("restore")
        try:
            gone = expected not in self.lookup(PROBE_SYMBOL, "check-restore")[1]
        except STEP_ERRORS as exc:
            gone, row["restore_check_error"] = True, str(exc)[-300:]  # Some tools answer an unknown name with an error.
        # A stale answer after the restore is the tool's own fault, kept beside the timing.
        row["stale_after_restore"] = bool(restored["verified"] and not gone)
        row["verified"] = bool(built and visible)
        if not row["verified"]:
            row.setdefault("error", "the index does not show the new symbol")


def run_cycle(recorder: Recorder, out: Path, repo: dict, tool: str, spec: dict, rep: int, position: int,
              timeout: float) -> list[dict]:
    state = out / f"{repo['name']}-{tool}-{rep}"
    state.mkdir()
    root = state / "repo"
    clone_revision(out, repo, root, state)
    env = bench_env(state, tool)
    adapter = Adapter(tool, spec["binary"], root, state, f"{repo['name']}-{tool}-{rep}",
                      custom_spec=spec.get("custom"), language=repo["language"])
    if tool == "devmap":
        paths = recorder.read(recorder.command(f"{repo['name']}-devmap-r{rep}-paths",
                                               [adapter.binary, "--json", "paths", str(root)], root, env))
        adapter.db = Path(paths["db_path"])
    base = {"repo": repo["name"], "tool": tool, "rep": rep, "position": position}
    cycle = Cycle(recorder, adapter, env, repo, base, timeout)
    before = measure_directory_bytes(state)
    rss = TreeRss(state)
    started = adapter.start(recorder, env, cycle.label)
    try:
        if not started:
            cycle.add("cold", None, False, error="the tool's daemon did not start")
            return cycle.samples
        with rss:
            cold = cycle.index("cold", cold=True)
        cold["peak_rss_mib"] = round(rss.peak_kib / 1024, 1)
        cold["store_mib"] = round((measure_directory_bytes(state) - before) / 2**20, 2)
        if cold["verified"] or cold.get("not_applicable"):
            if tool not in FULL_REBUILD:
                cycle.index("refresh")
            if tool == "aider":
                return cycle.samples  # A ranked, truncated map: it answers no symbol query.
            cycle.checked("query_search", cycle.search)
            cycle.checked("callers", cycle.callers)
            cycle.checked("mcp_search", cycle.mcp_search)
            cycle.checked("edit", cycle.edit)
    finally:
        adapter.stop(recorder, env, cycle.label)
        rss.reap()
    return cycle.samples


def summarize(samples: list[dict], reps: int) -> tuple[list[dict], list[dict]]:
    """Return (metrics, unverified). A cell needs every repetition verified."""
    cells: dict[tuple[str, str, str], list[dict]] = {}
    for row in samples:
        if row["stage"] != "restore":
            cells.setdefault((row["repo"], row["stage"], row["tool"]), []).append(row)
    metrics, unverified = [], []
    for (repo, stage, tool), rows in sorted(cells.items()):
        good = [row for row in rows if row["verified"]]
        if len(good) != reps or len(rows) != reps:
            reason = next((row.get("not_applicable") or row.get("error") for row in rows if not row["verified"]), None)
            unverified.append({
                "corpus": repo, "stage": stage, "tool": tool, "verified_reps": len(good), "reps": reps,
                "status": "not_applicable" if any(r.get("not_applicable") for r in rows) else "unverified",
                "reason": reason or "missing repetitions",
            })
            continue
        scale = 1000.0 if STAGE_UNITS[stage] == "s" else 1.0
        walls = [row["wall_ms"] / scale for row in good]
        metric = {"corpus": repo, "stage": stage, "tool": tool, "unit": STAGE_UNITS[stage], "n": len(walls),
                  "min": round(min(walls), 4), "median": round(statistics.median(walls), 4),
                  "max": round(max(walls), 4)}
        if stage == "cold":
            metric["peak_rss_mib"] = max(row["peak_rss_mib"] for row in good)
            metric["store_mib"] = max(row["store_mib"] for row in good)
        metrics.append(metric)
    return metrics, unverified


def render_report(summary: dict, unverified: list[dict]) -> str:
    names = {"cold": "Cold index (s)", "refresh": "Unchanged refresh (s)", "edit": "One-file edit (ms)",
             "query_search": "CLI symbol search (ms)", "callers": "CLI callers (ms)", "mcp_search": "Warm MCP search (ms)"}
    lines = [f"# {summary['title']}", "", *[f"- {note}" for note in summary["notes"]], "",
             f"Host: {summary['host']}. Each cell is min (median, max) over {summary['repeat_count']} repetitions.", "",
             "| Tool | Version |", "| --- | --- |"]
    lines += [f"| {t['label']} | `{t['version']}` |" for t in summary["tools"].values()]
    for corpus in summary["corpora"]:
        repo = corpus["name"]
        cells = {(m["stage"], m["tool"]): m for m in summary["metrics"] if m["corpus"] == repo}
        gaps = {(u["stage"], u["tool"]): u["status"] for u in unverified if u["corpus"] == repo}
        lines += ["", f"## {repo} (`{corpus['commit'][:12]}`, {corpus['files']} files)", "",
                  "| Tool | " + " | ".join(names.values()) + " | Store (MiB) | Peak RSS (MiB) |",
                  "| --- |" + " ---: |" * (len(names) + 2)]
        for tool, info in summary["tools"].items():
            row = []
            for stage in names:
                m = cells.get((stage, tool))
                digits = 2 if STAGE_UNITS[stage] == "s" else 1
                row.append(f"{m['min']:.{digits}f} ({m['median']:.{digits}f}, {m['max']:.{digits}f})" if m
                           else "n/a" if gaps.get((stage, tool)) == "not_applicable" or (stage, tool) not in gaps
                           else "unverified")
            cold = cells.get(("cold", tool), {})
            row += [str(cold.get("store_mib", "n/a")), str(cold.get("peak_rss_mib", "n/a"))]
            lines.append(f"| {info['label']} | " + " | ".join(row) + " |")
    failed = [u for u in unverified if u["status"] == "unverified"]
    if failed:
        lines += ["", "## Unverified cells", "", "| Corpus | Tool | Stage | Verified reps | Reason |",
                  "| --- | --- | --- | ---: | --- |"]
        for u in failed:
            reason = " ".join(str(u["reason"]).split()).replace("|", "\\|")[:200]
            lines.append(f"| {u['corpus']} | {u['tool']} | {u['stage']} | {u['verified_reps']}/{u['reps']} | {reason} |")
    return "\n".join(lines) + "\n"


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--config", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True, help="empty scratch directory; keep it short (unix sockets)")
    parser.add_argument("--reps", type=int, default=3)
    parser.add_argument("--timeout", type=float, default=600.0)
    parser.add_argument("--max-busy", type=float, default=0.10, help="wait before each cycle until the CPU is this idle")
    parser.add_argument("--run-id", required=True)
    parser.add_argument("--corpus-tier", choices=CORPUS_TIERS, default=None,
                        help="optional corpus size tier recorded in summary.json (small or large)")
    args = parser.parse_args(argv)
    config = json.loads(args.config.read_text())
    out = args.out.resolve()
    out.mkdir(parents=True, exist_ok=True)
    if any(out.iterdir()):
        raise BenchError(f"output directory is not empty: {out}")
    custom = validate_custom_peers(config, require_search=True)
    recorder = Recorder(out)
    samples: list[dict] = []
    schedule: list[dict] = []
    tools: dict[str, dict] = {}
    binaries_seen: dict[str, dict] = {}
    for tool, entry in config["tools"].items():
        by_language = entry["binary"] if isinstance(entry["binary"], dict) else None
        binaries = by_language or {"*": entry["binary"]}
        identities = {lang: binary_identity(path) for lang, path in binaries.items()}
        tools[tool] = {"label": entry["label"], "version": entry["version"], "interface": entry["interface"]}
        if not by_language:
            tools[tool]["sha256"] = identities["*"]["sha256"]
        binaries_seen[tool] = identities
    try:
        for repo in config["repositories"]:
            for rep, order in enumerate(rotated_orders(list(config["tools"]), args.reps)):
                for position, tool in enumerate(order):
                    binary = config["tools"][tool]["binary"]
                    binary = binary[repo["language"]] if isinstance(binary, dict) else binary
                    quiet, busy = wait_for_quiet(args.max_busy)
                    schedule.append({"repo": repo["name"], "rep": rep, "position": position, "tool": tool,
                                     "quiet": quiet, "cpu_busy_before": round(busy, 3)})
                    if quiet:
                        samples += run_cycle(recorder, out, repo, tool, {"binary": binary, "custom": custom.get(tool)},
                                             rep, position, args.timeout)
                    else:
                        samples.append({"repo": repo["name"], "tool": tool, "rep": rep, "position": position,
                                        "stage": "cold", "wall_ms": None, "verified": False, "error": "host was busy"})
                    # The clone and store are ours, made above; keep only the logs.
                    shutil.rmtree(out / f"{repo['name']}-{tool}-{rep}", ignore_errors=True)
                    print(f"{repo['name']} rep {rep} {tool} done", flush=True)
    finally:
        save(out / "samples.json", samples)
        save(out / "provenance.json", {
            "harness_commit": subprocess.run(["git", "-C", str(Path(__file__).parent), "rev-parse", "HEAD"], capture_output=True,
                                             text=True, check=True).stdout.strip(),
            "harness_sha256": hashlib.sha256(Path(__file__).read_bytes()).hexdigest(),
            "settings": {
                "reps": args.reps, "timeout_s": args.timeout, "max_busy": args.max_busy,
                **({"corpus_tier": args.corpus_tier} if args.corpus_tier is not None else {}),
            },
            "binaries": binaries_seen, "schedule": schedule})
    metrics, unverified = summarize(samples, args.reps)
    stale = sorted({f"{tools[s['tool']]['label']} on {s['repo']}" for s in samples if s.get("stale_after_restore")})
    if stale:
        config["notes"].append("Still returned the removed symbol after the edit was reverted and the index refreshed: "
                               + ", ".join(stale) + ".")
    slow_first: dict[tuple[str, str], list[float]] = {}
    for s in samples:
        if s["verified"] and s.get("first_query_ms", 0) > 5 * s["wall_ms"]:
            slow_first.setdefault((tools[s["tool"]]["label"], s["repo"]), []).append(s["first_query_ms"] / 1000)
    if slow_first:
        config["notes"].append("The caller time of a resident daemon is its second caller query; the first asks about another function. "
                               "First queries that took over five times as long: "
                               + ", ".join(f"{label} on {repo} {min(v):.1f} s" for (label, repo), v in sorted(slow_first.items())) + ".")
    memory = int(next(line.split()[1] for line in Path("/proc/meminfo").read_text().splitlines()
                      if line.startswith("MemTotal:"))) / 2**20
    summary = {
        "schema_version": 1, "run_id": args.run_id, "run_date": time.strftime("%Y-%m-%d", time.gmtime()),
        "session_id": args.run_id, "title": config["title"], "report_path": "REPORT.md",
        "raw_paths": ["provenance.json", "samples.json"],
        "host": f"{platform.system()} {platform.release()} {platform.machine()}, {os.cpu_count()} cores, {memory:.1f} GiB RAM",
        "repeat_count": args.reps, "interleaved": True, "primary_statistic": "min", "tools": tools,
        "corpora": [{"name": r["name"], "commit": r["revision"], "files": r["files"]} for r in config["repositories"]],
        "metrics": metrics, "notes": config["notes"],
    }
    if args.corpus_tier is not None:
        summary["corpus_tier"] = args.corpus_tier
    devmap_store_schema = resolve_devmap_store_schema(tools, binaries_seen)
    if devmap_store_schema is not None:
        summary["devmap_store_schema"] = devmap_store_schema
    save(out / "summary.json", summary)
    save(out / "unverified.json", unverified)
    (out / "REPORT.md").write_text(render_report(summary, unverified))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
