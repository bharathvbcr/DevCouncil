#!/usr/bin/env python3
"""Pinned local DevMap/CodeGraph/CBM comparison, with CLI and persistent MCP.

Run with --config JSON --out NEW_DIRECTORY. Config names absolute executable
paths and repositories [{name, path, revision}]. Only fresh clones are edited.
Raw native outputs and unsuccessful cells are retained; timings are descriptive,
never an accuracy score. No packages, credentials or providers are installed.
"""
from __future__ import annotations

import argparse
from contextlib import contextmanager
from dataclasses import dataclass
import hashlib
import json
import math
import os
from pathlib import Path
import platform
import random
import re
import selectors
import shutil
import signal
import statistics
import subprocess
import sys
import tempfile
import threading
import time
from typing import Any, Callable

_BENCH_DIR = str(Path(__file__).resolve().parent)
if _BENCH_DIR not in sys.path:
    sys.path.insert(0, _BENCH_DIR)

from adapters import (
    CALLERS_LIMIT,
    PeerAdapterPlugin,
    PeerCapabilities,
    PeerContext,
    competition_registry,
    run_preflight_suite,
)
from adapters.aider import parse_aider_repo_map
from adapters.cbm import locate_caller
from adapters.mcp_stdio import unwrap_mcp_result
from map_bench import BenchError, binary_identity, run
import ground_truth
import scip_oracle

MAX_RESPONSE = 16 * 1024 * 1024
MAX_SESSION_OUTPUT = 64 * 1024 * 1024
EDIT_LATENCY_REPEAT = (2, 60)
CUSTOM_PEER_TEMPLATE_KEYS = frozenset({"binary", "root", "state", "project", "query", "symbol", "limit"})
_TEMPLATE_FIELD_RE = re.compile(r"\{([^{}]+)\}")


@dataclass(frozen=True)
class PeerSpec:
    """Declarative specification for a locally runnable DevMap benchmark peer backed by a plugin."""
    name: str
    label: str
    capabilities: PeerCapabilities
    plugin: PeerAdapterPlugin
    env_overrides: Callable[[Path], dict[str, str]] | None = None

    @classmethod
    def from_plugin(cls, plugin: PeerAdapterPlugin) -> "PeerSpec":
        return cls(
            name=plugin.name,
            label=plugin.label,
            capabilities=plugin.capabilities(),
            plugin=plugin,
            env_overrides=plugin.env_overrides,
        )


def _build_peer_registry() -> dict[str, PeerSpec]:
    return {
        name: PeerSpec.from_plugin(plugin)
        for name, plugin in competition_registry().items()
    }


PEER_REGISTRY: dict[str, PeerSpec] = _build_peer_registry()
TOOLS: tuple[str, ...] = tuple(PEER_REGISTRY.keys())
# Edit-latency arms: config key -> tool kind. `devmap_b` is a second DevMap
# executable timed against the first in the same interleaved schedule.
ARMS: tuple[tuple[str, str], ...] = tuple(
    item
    for name, spec in PEER_REGISTRY.items()
    if spec.capabilities.incremental_edit
    for item in (
        ((name, name), ("devmap_b", "devmap")) if name == "devmap" else ((name, name),)
    )
)


def save(path: Path, value: object) -> None:
    path.write_text(json.dumps(value, indent=2, ensure_ascii=False) + "\n")


def stop(process: subprocess.Popen) -> None:
    # A completed leader can leave workers in its process group. This group
    # was created exclusively for this invocation, so clean it on every exit.
    try:
        os.killpg(process.pid, signal.SIGTERM)
    except ProcessLookupError:
        pass
    if process.poll() is None:
        try:
            os.killpg(process.pid, signal.SIGTERM)
        except ProcessLookupError:
            pass
        try:
            process.wait(timeout=3)
        except subprocess.TimeoutExpired:
            os.killpg(process.pid, signal.SIGKILL)
            process.wait(timeout=3)
    try:
        os.killpg(process.pid, 0)
    except ProcessLookupError:
        return
    # Give workers time to flush shutdown state even if the leader exited first.
    time.sleep(0.05)
    try:
        os.killpg(process.pid, signal.SIGKILL)
    except ProcessLookupError:
        pass


def parse_perf_instructions(text: str) -> int | None:
    """Parse retired user-space instruction count from `perf stat -x,` output."""
    for line in text.splitlines():
        parts = [part.strip() for part in line.split(",")]
        if len(parts) < 3:
            continue
        event = parts[2].lower()
        if "instructions" not in event:
            continue
        raw = parts[0].replace("_", "").replace(" ", "")
        if not raw or raw.startswith("<"):
            return None
        try:
            return int(float(raw))
        except ValueError:
            return None
    return None


def default_max_load() -> float:
    return max(2.0, float(os.cpu_count() or 2) * 0.5)


def check_host_load(
    max_load: float,
    load_fn: Callable[[], tuple[float, float, float]] = os.getloadavg,
) -> tuple[bool, float]:
    """Check 1-minute host load average against the hard load gate."""
    if max_load <= 0:
        raise BenchError(f"max_load must be positive, got {max_load}")
    load1 = float(load_fn()[0])
    return (load1 <= max_load, load1)


GRAPHIFY_NOT_FOUND_RE = re.compile(
    r"(?:Node '[^'\n]+' not found\.?|No node found for [^\n]+|Node not found:[^\n]*)"
)


class Recorder:
    def __init__(self, out: Path, default_timeout: float = 600.0):
        self.out = out
        self.default_timeout = default_timeout
        self.records: list[dict] = []

    def command(self, label: str, argv: list[str], cwd: Path, env: dict,
                timeout: float | None = None, collect_instructions: bool = False) -> dict:
        effective_timeout = self.default_timeout if timeout is None else timeout
        stem = f"{len(self.records):05}-{label}"
        perf_file: Path | None = None
        run_argv = argv
        instructions_status: str | None = None
        if collect_instructions:
            perf_bin = shutil.which("perf")
            if perf_bin:
                perf_file = self.out / f"{stem}.perf"
                run_argv = [perf_bin, "stat", "-e", "instructions:u", "-x,",
                            "-o", str(perf_file), "--", *argv]
            else:
                instructions_status = "unavailable"
        begin = time.perf_counter()
        with (self.out / f"{stem}.stdout").open("wb") as stdout, (
            self.out / f"{stem}.stderr"
        ).open("wb") as stderr:
            process = subprocess.Popen(run_argv, cwd=cwd, env=env, stdout=stdout,
                                       stderr=stderr, start_new_session=True)
            finished = threading.Event()
            finished_at: float | None = None
            def reap() -> None:
                nonlocal finished_at
                process.wait()
                finished_at = time.perf_counter()
                finished.set()
            waiter = threading.Thread(target=reap, daemon=True)
            waiter.start()
            deadline = time.monotonic() + effective_timeout
            output_limited = False
            while not finished.wait(min(0.05, max(0, deadline - time.monotonic()))):
                if stdout.tell() > MAX_RESPONSE or stderr.tell() > MAX_RESPONSE:
                    output_limited = True
                    break
                if time.monotonic() >= deadline:
                    break
            timed_out = not finished.is_set() and not output_limited
            # Measure completion before cleanup; a worker shutdown is recorded
            # separately, not charged to an already completed query.
            elapsed = ((finished_at or time.perf_counter()) - begin) * 1000
            try:
                stop(process)
            finally:
                waiter.join(timeout=3)
            output_sizes = {"stdout": os.fstat(stdout.fileno()).st_size,
                            "stderr": os.fstat(stderr.fileno()).st_size}
            # A fast process can finish before the polling loop observes its
            # output. Budget qualification must include completed processes.
            output_limited = output_limited or any(size > MAX_RESPONSE for size in output_sizes.values())
        record = {"label": label, "command": argv, "cwd": str(cwd),
                  "wall_ms": elapsed,
                  "cleanup_ms": (time.perf_counter() - begin) * 1000 - elapsed,
                  "exit_code": process.returncode, "timed_out": timed_out,
                  "output_limited": output_limited,
                  "output_bytes": output_sizes,
                  "ok": process.returncode == 0 and not timed_out and not output_limited,
                  "stdout": f"{stem}.stdout", "stderr": f"{stem}.stderr"}
        if collect_instructions:
            retired = None
            if perf_file is not None and perf_file.is_file():
                retired = parse_perf_instructions(perf_file.read_text(errors="replace"))
            record["instructions_retired"] = retired
            record["instructions_status"] = (
                "measured" if retired is not None else (instructions_status or "unavailable")
            )
        self.record(record)
        return record

    def record(self, record: dict) -> None:
        record["measurement_id"] = len(self.records)
        self.records.append(record)
        with (self.out / "measurements.jsonl").open("a") as stream:
            stream.write(json.dumps(record) + "\n")

    def checkpoint(self) -> None:
        with (self.out / "measurements.jsonl").open("w") as stream:
            for record in self.records:
                stream.write(json.dumps(record) + "\n")

    def read(self, record: dict) -> object:
        if not record["ok"]:
            raise BenchError(f"failed cell: {record['label']}; see {record['stderr']}")
        path = self.out / record["stdout"]
        if path.stat().st_size > MAX_RESPONSE:
            raise BenchError(f"response exceeds {MAX_RESPONSE} bytes: {path}")
        return json.loads(path.read_bytes())

    def read_output(self, record: dict, tool: str) -> object:
        if not record["ok"]:
            if record.get("timed_out") or record.get("output_limited"):
                raise BenchError(f"failed cell: {record['label']}; see {record['stderr']}")
            if tool == "graphify":
                stdout_path = self.out / record["stdout"]
                stderr_path = self.out / record["stderr"]
                if stdout_path.stat().st_size <= MAX_RESPONSE and stderr_path.stat().st_size <= MAX_RESPONSE:
                    # Graphify fails when a name is ambiguous (on stderr) or not found (exit 4).
                    said = stderr_path.read_text(encoding="utf-8", errors="replace")
                    if said.startswith("Ambiguous: "):
                        return {"native_text": said}
                    if GRAPHIFY_NOT_FOUND_RE.fullmatch(said.strip()):
                        return {"native_text": said}
                    out_text = stdout_path.read_text(encoding="utf-8", errors="replace")
                    if GRAPHIFY_NOT_FOUND_RE.fullmatch(out_text.strip()):
                        return {"native_text": out_text}
            raise BenchError(f"failed cell: {record['label']}; see {record['stderr']}")
        path = self.out / record["stdout"]
        if path.stat().st_size > MAX_RESPONSE:
            raise BenchError(f"response exceeds {MAX_RESPONSE} bytes: {path}")
        raw = path.read_bytes()
        try:
            return json.loads(raw)
        except json.JSONDecodeError:
            if tool in ("graphify", "aider"):
                return {"native_text": raw.decode("utf-8", errors="replace")}
            raise


class MCP:
    """One bounded stdio session. Records actual startup separately from queries."""
    def __init__(self, argv: list[str], cwd: Path, env: dict, stderr: Path):
        self.started = time.perf_counter()
        self.stderr = stderr.open("wb")
        self.frames = stderr.with_suffix(".frames.jsonl").open("ab")
        self.process = subprocess.Popen(argv, cwd=cwd, env=env, stdin=subprocess.PIPE,
                                        stdout=subprocess.PIPE, stderr=self.stderr,
                                        start_new_session=True)
        self.selector = selectors.DefaultSelector()
        self.selector.register(self.process.stdout, selectors.EVENT_READ)
        self.buffer = b""
        self.serial = 0
        self.received_bytes = 0
        self.tools: dict[str, dict] = {}

    def close(self) -> None:
        if self.process.stdin:
            self.process.stdin.close()
        try:
            self.process.wait(timeout=3)
        except subprocess.TimeoutExpired:
            stop(self.process)
        stop(self.process)
        self.selector.close()
        if self.process.stdout:
            self.process.stdout.close()
        self.stderr.close()
        self.frames.close()

    def request(self, method: str, params: dict, timeout: float = 60) -> object:
        self.serial += 1
        request_id = self.serial
        assert self.process.stdin is not None
        self.process.stdin.write((json.dumps({"jsonrpc": "2.0", "id": request_id,
                                             "method": method, "params": params}) + "\n").encode())
        self.process.stdin.flush()
        deadline = time.monotonic() + timeout
        request_bytes = len(self.buffer)
        while time.monotonic() < deadline:
            if os.fstat(self.stderr.fileno()).st_size > MAX_RESPONSE:
                raise BenchError("MCP stderr exceeds response budget")
            while b"\n" in self.buffer:
                line, self.buffer = self.buffer.split(b"\n", 1)
                self.frames.write(line + b"\n")
                self.frames.flush()
                value = json.loads(line)
                if value.get("id") != request_id:
                    continue
                if "error" in value:
                    raise BenchError(f"MCP {method}: {value['error']}")
                return value["result"]
            # Poll stderr even if a server stops producing stdout. File-backed
            # logs can overshoot between polls, but cannot qualify as a pass.
            if not self.selector.select(min(0.05, max(0, deadline - time.monotonic()))):
                continue
            assert self.process.stdout is not None
            chunk = os.read(self.process.stdout.fileno(), 65536)
            if not chunk:
                raise BenchError("MCP stdout closed before matching response")
            request_bytes += len(chunk)
            self.received_bytes += len(chunk)
            if request_bytes > MAX_RESPONSE or self.received_bytes > MAX_SESSION_OUTPUT:
                raise BenchError("MCP output exceeds aggregate response/session budget")
            self.buffer += chunk
            if len(self.buffer) > MAX_RESPONSE:
                raise BenchError("MCP frame exceeds response budget")
        raise BenchError(f"MCP {method} timed out after {timeout}s")

    def initialize(self) -> object:
        result = self.request("initialize", {"protocolVersion": "2025-11-25",
            "clientInfo": {"name": "devmap-competition-bench", "version": "1"},
            "capabilities": {}})
        assert self.process.stdin is not None
        self.process.stdin.write(b'{"jsonrpc":"2.0","method":"notifications/initialized"}\n')
        self.process.stdin.flush()
        listing = self.request("tools/list", {})
        self.tools = {tool["name"]: tool for tool in listing["tools"]}
        return {"initialize": result, "tools": listing}

    def call(self, name: str, arguments: dict) -> object:
        if name not in self.tools:
            raise BenchError(f"server did not advertise {name}")
        result = self.request("tools/call", {"name": name, "arguments": arguments})
        if result.get("isError"):
            raise BenchError(f"tool error: {result}")
        return result


unwrap = unwrap_mcp_result


def _validate_argv_template(peer: str, field: str, value: object) -> list[str]:
    if not isinstance(value, list) or not value or any(not isinstance(tok, str) or not tok for tok in value):
        raise BenchError(f"custom_peers.{peer}.{field} must be a non-empty list of non-empty strings")
    for tok in value:
        for placeholder in _TEMPLATE_FIELD_RE.findall(tok):
            if placeholder not in CUSTOM_PEER_TEMPLATE_KEYS:
                raise BenchError(
                    f"custom_peers.{peer}.{field} uses unsupported placeholder {{{placeholder}}}; "
                    f"allowed: {sorted(CUSTOM_PEER_TEMPLATE_KEYS)}"
                )
    return list(value)


def validate_custom_peers(config: dict, *, require_search: bool = False) -> dict[str, dict]:
    """Validate optional config['custom_peers'] block for locally runnable CLI peers."""
    raw = config.get("custom_peers")
    if raw is None:
        return {}
    if not isinstance(raw, dict):
        raise BenchError("config['custom_peers'] must be a JSON object mapping peer name to spec")
    reserved = {key for key, _ in ARMS} | {tool for _, tool in ARMS}
    validated: dict[str, dict] = {}
    for name, spec in raw.items():
        if not isinstance(name, str) or not re.fullmatch(r"[a-z0-9_-]{1,40}", name):
            raise BenchError(f"invalid custom peer name: {name!r}")
        if name in reserved:
            raise BenchError(f"custom peer name {name!r} collides with built-in tool or arm")
        if config.get(name):
            raise BenchError(f"custom peer name {name!r} collides with top-level config entry")
        if not isinstance(spec, dict):
            raise BenchError(f"custom_peers.{name} must be a JSON object")
        binary = spec.get("binary")
        if not isinstance(binary, str) or not binary.strip():
            raise BenchError(f"custom_peers.{name}.binary must be a non-empty string path")
        build = _validate_argv_template(name, "build", spec.get("build"))
        build_cold = _validate_argv_template(name, "build_cold", spec["build_cold"]) if "build_cold" in spec else build
        search = _validate_argv_template(name, "search", spec["search"]) if spec.get("search") is not None else None
        if require_search and search is None:
            raise BenchError(f"custom_peers.{name}.search is required in latency mode")
        callers = _validate_argv_template(name, "callers", spec["callers"]) if spec.get("callers") is not None else None
        json_path = spec.get("json_path")
        if json_path is not None:
            if not isinstance(json_path, str) or not json_path.strip():
                raise BenchError(f"custom_peers.{name}.json_path must be a non-empty dotted path string")
            if any(not part for part in json_path.split(".")):
                raise BenchError(f"custom_peers.{name}.json_path has empty segment: {json_path!r}")
        validated[name] = {
            "binary": binary,
            "build": build,
            "build_cold": build_cold,
            "search": search,
            "callers": callers,
            "json_path": json_path,
        }
    return validated


def _expand_custom_template(template: list[str], values: dict[str, str]) -> list[str]:
    try:
        return [tok.format(**values) for tok in template]
    except KeyError as exc:
        raise BenchError(f"missing custom_peers template parameter: {exc}") from exc


def _custom_projection(tool: str, value: object, custom_spec: dict, *, cap_limit: int) -> tuple[set[tuple[str, str]], bool]:
    """Strict JSON projection for config-defined custom_peers: requires {file, symbol} rows."""
    root = value
    json_path = custom_spec.get("json_path")
    if json_path:
        cur = value
        for segment in json_path.split("."):
            if not isinstance(cur, dict) or segment not in cur:
                raise BenchError(f"custom peer {tool} response missing json_path segment {segment!r}")
            cur = cur[segment]
        items = cur
    elif isinstance(value, list):
        items = value
    elif isinstance(value, dict) and isinstance(value.get("items"), list):
        items = value["items"]
    else:
        raise BenchError(f"unrecognized {tool} custom peer response; expected list or {{'items': [...]}}")
    if not isinstance(items, list):
        raise BenchError(f"custom peer {tool} projected payload must be a list")
    rows: set[tuple[str, str]] = set()
    for row in items:
        if not isinstance(row, dict):
            raise BenchError(f"malformed {tool} custom peer row: expected object")
        file_path = row.get("file")
        symbol_name = row.get("symbol")
        if not isinstance(file_path, str) or not file_path.strip() or not isinstance(symbol_name, str) or not symbol_name.strip():
            raise BenchError(f"malformed {tool} custom peer row: requires non-empty string 'file' and 'symbol'")
        rows.add((file_path, symbol_name.rsplit("::", 1)[-1].rsplit(".", 1)[-1]))
    incomplete = bool(root.get("truncated") or root.get("has_more")) if isinstance(root, dict) else False
    incomplete = incomplete or len(items) >= cap_limit
    return rows, incomplete


def _strip_repo_prefix(file_path: str, prefix: object) -> str:
    if isinstance(prefix, str) and prefix and file_path.startswith(prefix + "/"):
        return file_path[len(prefix) + 1:]
    return file_path


def search_projection(
    tool: str,
    value: object,
    *,
    custom_spec: dict | None = None,
) -> tuple[set[tuple[str, str]], bool]:
    """Definition-only projection. Missing/unknown schemas fail, never imply absence."""
    value = unwrap(value)
    if custom_spec is not None:
        return _custom_projection(tool, value, custom_spec, cap_limit=100)
    if tool == "devmap" and isinstance(value, dict) and "items" in value:
        if value.get("resolution") != "Available":
            raise BenchError("DevMap search resolution is not Available")
        total, shown, hidden = value["total"], value["shown"], value["hidden"]
        if any(type(n) is not int or n < 0 for n in (total, shown, hidden)) or shown != len(value["items"]):
            raise BenchError("inconsistent DevMap search counts")
        return {(x["file_path"], x["symbol_name"]) for x in value["items"]}, bool(value["truncated"] or hidden or total != shown)
    if tool == "codegraph":
        if isinstance(value, list):
            return {(x["node"]["filePath"], x["node"]["name"]) for x in value}, len(value) >= 100
        if isinstance(value, dict) and "native_text" in value:
            # Current native MCP search renders one block per symbol. Keep the
            # parser anchored to its observed schema; changed prose is a refusal.
            text = value["native_text"]
            if re.fullmatch(r'No results found for "[^"\n]+"', text):
                return set(), False
            count = re.match(r"\*\*Search Results \((\d+) found\)\*\*\n", text)
            rows = re.findall(r"(?:^|\n)\*\*([^*\n]+)\*\* \([^\n]+\)\n([^\n]+):\d+\n", text)
            if count and len(rows) == int(count[1]):
                return {(path, name) for name, path in rows}, len(rows) >= 100 or "output truncated" in text
    if tool == "cbm" and isinstance(value, dict) and "groups" in value:
        columns = value["cols"]
        if "name" not in columns:
            raise BenchError("CBM search projection lacks name column")
        col = columns.index("name")
        return {(group["file"], row[col]) for group in value["groups"] for row in group["rows"]}, bool(value["has_more"])
    if tool == "gitnexus" and isinstance(value, dict):
        if value.get("status") == "not_found" or (
            isinstance(value.get("error"), str)
            and re.fullmatch(r"Symbol '[^'\n]+' not found", value["error"])
        ):
            return set(), False
        if "error" in value:
            raise BenchError(f"GitNexus search returned error: {value['error']}")
        if value.get("status") == "found":
            sym = value.get("symbol")
            if not isinstance(sym, dict):
                raise BenchError("GitNexus search response missing symbol object")
            file_path, name = sym.get("filePath"), sym.get("name")
            if not isinstance(file_path, str) or not file_path or not isinstance(name, str) or not name:
                raise BenchError("GitNexus search symbol missing filePath or name")
            return {(file_path, name)}, bool(value.get("truncated") or value.get("has_more"))
        if isinstance(value.get("results"), list):
            rows = set()
            for item in value["results"]:
                if not isinstance(item, dict) or not isinstance(item.get("filePath"), str) or not item["filePath"] or not isinstance(item.get("name"), str) or not item["name"]:
                    raise BenchError("malformed GitNexus search result row")
                rows.add((item["filePath"], item["name"]))
            return rows, bool(value.get("truncated") or value.get("has_more") or len(rows) >= 100)
    if tool == "graphify" and isinstance(value, dict):
        if isinstance(value.get("native_text"), str):
            text = value["native_text"]
            stripped = text.strip()
            if GRAPHIFY_NOT_FOUND_RE.fullmatch(stripped):
                return set(), False
            first_line = text.splitlines()[0] if text.splitlines() else ""
            m_node = re.match(r"^Node:\s+([^\s()]+)(?:\(\))?\s*$", first_line)
            m_src = re.search(r"^\s+Source:\s+([^\s:]+)(?:\s+L\d+|:L?\d+)?\s*$", text, re.M)
            if m_node and m_src:
                return {(m_src.group(1), m_node.group(1).lstrip("."))}, False
        if isinstance(value.get("nodes"), list):
            rows = set()
            for node in value["nodes"]:
                if not isinstance(node, dict) or not isinstance(node.get("file"), str) or not isinstance(node.get("name"), str):
                    raise BenchError("malformed Graphify node row")
                rows.add((node["file"], node["name"]))
            return rows, bool(value.get("truncated"))
    if tool == "gortex" and isinstance(value, dict) and isinstance(value.get("results"), list):
        rows = set()
        for row in value["results"]:
            if not isinstance(row, dict):
                raise BenchError("malformed Gortex search row")
            file_path, name = row.get("file_path"), row.get("name")
            if not isinstance(file_path, str) or not file_path or not isinstance(name, str) or not name:
                raise BenchError("Gortex search row missing file_path or name")
            prefix = row.get("repo_prefix") or row.get("project_id") or value.get("repo_prefix") or value.get("project_id")
            rows.add((_strip_repo_prefix(file_path, prefix), name))
        incomplete = bool(
            value.get("_truncated_by_budget")
            or value.get("truncated")
            or value.get("next_cursor")
            or value.get("has_more")
            or len(rows) >= 100
        )
        return rows, incomplete
    if tool == "serena" and isinstance(value, list):
        rows = set()
        for item in value:
            if not isinstance(item, dict) or not isinstance(item.get("relative_path"), str) or not isinstance(item.get("name_path"), str):
                raise BenchError("malformed Serena symbol row")
            rows.add((item["relative_path"], _serena_name(item["name_path"])))
        return rows, False
    if tool == "serena" and isinstance(value, dict) and isinstance(value.get("symbols"), list):
        rows = set()
        for item in value["symbols"]:
            if not isinstance(item, dict) or not isinstance(item.get("relative_path"), str) or not isinstance(item.get("name"), str):
                raise BenchError("malformed Serena search row")
            rows.add((item["relative_path"], item["name"]))
        return rows, bool(value.get("truncated"))
    if tool == "aider" and isinstance(value, dict):
        if isinstance(value.get("native_text"), str):
            return parse_aider_repo_map(value["native_text"]), False
        if isinstance(value.get("tags"), list):
            rows = set()
            for tag in value["tags"]:
                if not isinstance(tag, dict) or not isinstance(tag.get("rel_fname"), str) or not isinstance(tag.get("name"), str):
                    raise BenchError("malformed Aider tag row")
                if tag.get("kind") in (None, "def"):
                    rows.add((tag["rel_fname"], tag["name"]))
            return rows, bool(value.get("truncated"))
    if tool == "scip" and isinstance(value, dict) and isinstance(value.get("definitions"), list):
        rows = set()
        for entry in value["definitions"]:
            if isinstance(entry, list) and len(entry) >= 2 and isinstance(entry[0], str) and isinstance(entry[1], str):
                rows.add((entry[0], entry[1]))
            elif isinstance(entry, dict) and isinstance(entry.get("file"), str) and isinstance(entry.get("symbol"), str):
                rows.add((entry["file"], entry["symbol"]))
            else:
                raise BenchError("malformed SCIP definition row")
        return rows, bool(value.get("truncated"))
    if tool == "codeql" and isinstance(value, dict):
        if isinstance(value.get("#select"), dict) and isinstance(value["#select"].get("tuples"), list):
            rows = set()
            for tup in value["#select"]["tuples"]:
                if not isinstance(tup, list) or len(tup) < 2 or not isinstance(tup[0], str) or not isinstance(tup[1], str):
                    raise BenchError("malformed CodeQL #select tuple")
                rows.add((tup[0], tup[1]))
            return rows, bool(value.get("truncated"))
        if isinstance(value.get("results"), list):
            rows = set()
            for item in value["results"]:
                if not isinstance(item, dict) or not isinstance(item.get("file"), str) or not isinstance(item.get("symbol"), str):
                    raise BenchError("malformed CodeQL search row")
                rows.add((item["file"], item["symbol"]))
            return rows, bool(value.get("truncated"))
    if tool == "semgrep" and isinstance(value, dict) and isinstance(value.get("results"), list) and isinstance(value.get("errors"), list):
        errors = [e for e in value["errors"] if not (isinstance(e, dict) and e.get("level") == "warn")]
        if errors:
            raise BenchError(f"Semgrep reported errors: {errors}")
        rows = set()
        for item in value["results"]:
            if not isinstance(item, dict) or not isinstance(item.get("path"), str):
                raise BenchError("malformed Semgrep result row")
            name = item.get("symbol")
            if name is None and isinstance(item.get("extra"), dict):
                metavars = item["extra"].get("metavars")
                if isinstance(metavars, dict) and isinstance(metavars.get("$NAME"), dict):
                    name = metavars["$NAME"].get("abstract_content")
            if name is None and isinstance(item.get("extra"), dict):
                # An ad-hoc --pattern run echoes the pattern as the message.
                named = re.match(r"(?:def|func|fn|function) (\w+)\(", str(item["extra"].get("message")))
                name = named[1] if named else None
            if not isinstance(name, str) or not name:
                raise BenchError("Semgrep result missing symbol name")
            rows.add((item["path"], name))
        return rows, bool(value.get("truncated"))
    raise BenchError(f"unrecognized {tool} search response; native output retained")


def manifest(root: Path) -> list[dict]:
    paths = subprocess.check_output(["git", "ls-files", "-z"], cwd=root).split(b"\0")
    return [{"path": os.fsdecode(path), "bytes": (root / os.fsdecode(path)).stat().st_size,
             "sha256": hashlib.sha256((root / os.fsdecode(path)).read_bytes()).hexdigest()}
            for path in paths if path and (root / os.fsdecode(path)).is_file()
            and not (root / os.fsdecode(path)).is_symlink()]


@contextmanager
def run_at_exit():
    """Yield a list; call what was appended to it, last first, however the block ends."""
    steps: list[Callable[[], object]] = []
    try:
        yield steps
    finally:
        while steps:
            steps.pop()()


@contextmanager
def source_guard(root: Path, baseline: list[dict], state: Path):
    try:
        yield
    finally:
        mismatches = []
        for row in baseline:
            try:
                current = hashlib.sha256((root / row["path"]).read_bytes()).hexdigest()
                if current != row["sha256"]:
                    mismatches.append({"path": row["path"], "reason": "hash changed"})
            except OSError as exc:
                mismatches.append({"path": row["path"], "reason": str(exc)})
        save(state / "source-verification.json", {"checked": len(baseline), "mismatches": mismatches})
        if mismatches:
            raise BenchError(f"corpus changed unexpectedly: {state}; comparative timings invalid")


def fixture_sources() -> dict[str, str]:
    return {
        "python.py": "def audit_python_leaf():\n    return 1\n\ndef audit_python_caller():\n    return audit_python_leaf()\n",
        "go.go": "package audit\nfunc audit_go_leaf() int { return 1 }\nfunc audit_go_caller() int { return audit_go_leaf() }\n",
        "rust.rs": "fn audit_rust_leaf() -> i32 { 1 }\nfn audit_rust_caller() -> i32 { audit_rust_leaf() }\n",
        "javascript.js": "function audit_javascript_leaf() { return 1; }\nfunction audit_javascript_caller() { return audit_javascript_leaf(); }\n",
        "typescript.ts": "function audit_typescript_leaf(): number { return 1; }\nfunction audit_typescript_caller(): number { return audit_typescript_leaf(); }\n",
        "c.c": "int audit_c_leaf(void) { return 1; }\nint audit_c_caller(void) { return audit_c_leaf(); }\n",
        "cpp.cpp": "int audit_cpp_leaf() { return 1; }\nint audit_cpp_caller() { return audit_cpp_leaf(); }\n",
        "java.java": "class AuditJava { static int audit_java_leaf() { return 1; }\nstatic int audit_java_caller() { return audit_java_leaf(); } }\n",
        "ruby.rb": "def audit_ruby_leaf\n  1\nend\ndef audit_ruby_caller\n  audit_ruby_leaf()\nend\n",
        "swift.swift": "func audit_swift_leaf() -> Int { return 1 }\nfunc audit_swift_caller() -> Int { return audit_swift_leaf() }\n",
    }


def qualify_search(
    record: dict,
    tool: str,
    native: object,
    expected: set[tuple[str, str]],
    *,
    custom_spec: dict | None = None,
) -> dict:
    try:
        rows, incomplete = search_projection(tool, native, custom_spec=custom_spec)
        normalized = {(path, name.rsplit(".", 1)[-1]) for path, name in rows}
        status = "incomplete" if incomplete else "passed" if normalized == expected else "incorrect"
        record["semantic_status"] = status
        return {"expected": sorted(expected), "returned": sorted(normalized),
                "incomplete": incomplete, "passed": status == "passed"}
    except (BenchError, ValueError, KeyError, TypeError, IndexError) as exc:
        record["semantic_status"] = "unverified"
        return {"status": "unverified", "error": str(exc)}


def measure_directory_bytes(path: Path) -> int:
    """Return total on-disk bytes for all regular files under `path` (0 if absent)."""
    if not path.exists():
        return 0
    if path.is_file():
        return path.stat().st_size
    total = 0
    for entry in path.rglob("*"):
        try:
            if entry.is_file() and not entry.is_symlink():
                total += entry.stat().st_size
        except OSError:
            continue
    return total


def measure_cbm_store_bytes(root: Path, state: Path) -> dict[str, int]:
    """Measure on-disk store size for codebase-memory-mcp (cache dir + repo artifact)."""
    cache_dir = state / "cbm"
    repo_store_dir = root / ".codebase-memory"
    cache_bytes = measure_directory_bytes(cache_dir)
    repo_artifact_bytes = measure_directory_bytes(repo_store_dir)
    return {
        "cache_dir_bytes": cache_bytes,
        "repo_artifact_bytes": repo_artifact_bytes,
        "total_bytes": cache_bytes + repo_artifact_bytes,
    }


class Adapter:
    def __init__(
        self,
        tool: str,
        binary: str,
        root: Path,
        state: Path,
        project: str,
        *,
        custom_spec: dict | None = None,
        cbm_persistence: bool = True,
        language: str | None = None,
    ):
        self.tool, self.binary, self.root, self.state, self.project = tool, binary, root, state, project
        self.db = state / "devmap.sqlite"
        self.custom_spec = custom_spec
        self.cbm_persistence = cbm_persistence
        self.language = language
        self._source_files: list[str] | None = None
        if custom_spec is not None:
            self.spec: PeerSpec | None = None
            self.plugin: PeerAdapterPlugin | None = None
            self.capabilities = PeerCapabilities(
                cli_search=custom_spec.get("search") is not None,
                cli_callers=custom_spec.get("callers") is not None,
                mcp_server=False,
                incremental_edit=custom_spec.get("search") is not None,
                daemon_mode=False,
            )
        else:
            if tool not in PEER_REGISTRY:
                raise BenchError(f"unregistered peer tool: {tool!r}")
            self.spec = PEER_REGISTRY[tool]
            self.plugin = self.spec.plugin
            self.capabilities = self.spec.capabilities

    def _ctx(self, *, def_file: str | None = None, def_line: int | None = None) -> PeerContext:
        return PeerContext(
            binary=self.binary,
            root=self.root,
            state=self.state,
            project=self.project,
            db=self.db,
            language=self.language,
            def_file=def_file,
            def_line=def_line,
            cbm_persistence=self.cbm_persistence,
        )

    def _template_vars(self, *, query: str = "", symbol: str = "", limit: int = 100) -> dict[str, str]:
        return {
            "binary": self.binary,
            "root": str(self.root),
            "state": str(self.state),
            "project": self.project,
            "query": query,
            "symbol": symbol,
            "limit": str(limit),
        }

    def build(self, cold: bool = False) -> list[str] | None:
        if self.custom_spec is not None:
            template = self.custom_spec["build_cold"] if cold else self.custom_spec["build"]
            return _expand_custom_template(template, self._template_vars())
        assert self.plugin is not None
        return self.plugin.build(self._ctx(), cold=cold)

    def _lifecycle(self, recorder: "Recorder", env: dict, label: str, phase: str) -> bool:
        if self.plugin is None:
            return True
        commands = getattr(self.plugin, f"{phase}_commands")(self._ctx())
        return all([recorder.command(f"{label}-daemon-{phase}", spec.argv, spec.cwd or self.root, env, timeout=60)["ok"]
                    for spec in commands])

    def start(self, recorder: "Recorder", env: dict, label: str) -> bool:
        """Bring up the peer's documented resident daemon, if it has one."""
        started = self._lifecycle(recorder, env, label, "start")
        spec = self.plugin.ready_command(self._ctx()) if self.plugin is not None else None
        deadline = time.monotonic() + 60
        while started and spec is not None:
            if recorder.command(f"{label}-daemon-ready", spec.argv, spec.cwd or self.root, env, timeout=30)["ok"]:
                break
            if time.monotonic() > deadline:
                return False
            time.sleep(0.5)
        return started

    def stop(self, recorder: "Recorder", env: dict, label: str) -> None:
        self._lifecycle(recorder, env, label, "stop")

    def source_files(self) -> list[str]:
        if self._source_files is None:
            self._source_files = [row["path"] for row in manifest(self.root)]
        return self._source_files

    def callers_requalified(self, symbol: str, payload: object, definition: tuple[str, int] | None) -> str | None:
        if self.plugin is None or definition is None:
            return None
        ctx = self._ctx(def_file=definition[0], def_line=definition[1])
        return self.plugin.callers_requalified(ctx, symbol, unwrap(payload))

    def callers_call_after_search(
        self, symbol: str, found: object, def_file: str | None = None
    ) -> tuple[str, dict] | None:
        if self.plugin is None:
            return None
        spec = self.plugin.callers_mcp_after_search(self._ctx(def_file=def_file), symbol, found)
        return (spec.tool, spec.arguments) if spec is not None else None

    def search(self, query: str, path_prefix: str | None = None) -> list[str] | None:
        if self.custom_spec is not None:
            template = self.custom_spec.get("search")
            if template is None:
                raise BenchError(f"custom peer {self.tool} does not define a 'search' argv template")
            return _expand_custom_template(template, self._template_vars(query=query, limit=100))
        assert self.plugin is not None
        if not self.capabilities.cli_search:
            return None
        return self.plugin.search(self._ctx(), query, path_prefix=path_prefix)

    def callers(self, symbol: str) -> list[str] | None:
        """Direct callers of `symbol` over CLI."""
        if self.custom_spec is not None:
            template = self.custom_spec.get("callers")
            if template is None:
                return None
            return _expand_custom_template(template, self._template_vars(symbol=symbol, limit=CALLERS_LIMIT))
        assert self.plugin is not None
        if not self.capabilities.cli_callers:
            return None
        return self.plugin.callers(self._ctx(), symbol)

    def has_custom_search_pipeline(self) -> bool:
        return self.plugin is not None and self.plugin.has_custom_search_pipeline()

    def has_custom_callers_pipeline(self) -> bool:
        return self.plugin is not None and self.plugin.has_custom_callers_pipeline()

    def execute_search_pipeline(
        self,
        query: str,
        recorder: Recorder,
        label_prefix: str,
        env: dict,
    ) -> dict:
        assert self.plugin is not None
        def _run_step(step_label: str, argv: list[str], cwd: Path, step_env: dict[str, str]) -> dict:
            rec = recorder.command(f"{label_prefix}-{step_label}", argv, cwd, step_env)
            return {**rec, "stdout_path": str(recorder.out / rec["stdout"])}
        return self.plugin.execute_search_pipeline(self._ctx(), query, _run_step, env)

    def execute_callers_pipeline(
        self,
        symbol: str,
        recorder: Recorder,
        label_prefix: str,
        env: dict,
    ) -> dict:
        assert self.plugin is not None
        def _run_step(step_label: str, argv: list[str], cwd: Path, step_env: dict[str, str]) -> dict:
            rec = recorder.command(f"{label_prefix}-{step_label}", argv, cwd, step_env)
            return {**rec, "stdout_path": str(recorder.out / rec["stdout"])}
        return self.plugin.execute_callers_pipeline(self._ctx(), symbol, _run_step, env)

    def callers_call(self, symbol: str) -> tuple[str, dict] | None:
        """Direct callers of `symbol` over persistent MCP."""
        if self.custom_spec is not None:
            return None
        assert self.plugin is not None
        if not self.capabilities.mcp_server:
            return None
        spec = self.plugin.callers_mcp(self._ctx(), symbol)
        return (spec.tool, spec.arguments) if spec is not None else None

    def server(self) -> list[str] | None:
        if self.custom_spec is not None:
            return None
        assert self.plugin is not None
        if not self.capabilities.mcp_server:
            return None
        return self.plugin.server(self._ctx())

    def search_call(self, query: str) -> tuple[str, dict] | None:
        if self.custom_spec is not None:
            return None
        assert self.plugin is not None
        if not self.capabilities.mcp_server:
            return None
        spec = self.plugin.search_mcp(self._ctx(), query)
        return (spec.tool, spec.arguments) if spec is not None else None


def measure_search(recorder: Recorder, adapter: Adapter, label: str, env: dict,
                   query: str, expected: set[tuple[str, str]],
                   *, path_prefix: str | None = None) -> tuple[dict, dict]:
    if adapter.has_custom_search_pipeline():
        res = adapter.execute_search_pipeline(query, recorder, label, env)
        sample = {"label": label, "ok": bool(res.get("ok")), "wall_ms": float(res.get("wall_ms", 0.0))}
        recorder.record(sample)
        if not res.get("ok"):
            sample["semantic_status"] = "unverified"
            return sample, {"status": "unverified", "error": res.get("error", "pipeline failed")}
        checked = qualify_search(sample, adapter.tool, res["payload"], expected, custom_spec=adapter.custom_spec)
        return sample, checked
    sample = recorder.command(label, adapter.search(query, path_prefix=path_prefix), adapter.root, env)
    try:
        checked = qualify_search(
            sample,
            adapter.tool,
            recorder.read_output(sample, adapter.tool),
            expected,
            custom_spec=adapter.custom_spec,
        )
    except (BenchError, ValueError) as exc:
        sample["semantic_status"] = "unverified"
        checked = {"status": "unverified", "error": str(exc)}
    return sample, checked


def ask_callers(adapter: Adapter, symbol: str, definition: tuple[str, int] | None,
                ask: Callable[[str], object]) -> dict:
    """One tool's callers of `symbol`. A tool that answers "ambiguous, name one" is asked
    again for the definition the truth is about, as an agent would: Graphify may want the
    file first and then the line."""
    payload = ask(symbol)
    asked = {symbol}
    while True:
        try:
            returned, incomplete, _ = callers_projection(
                adapter.tool, symbol, payload, custom_spec=adapter.custom_spec,
                files=adapter.source_files(), root=adapter.root)
            return {"status": "measured", "returned": returned, "incomplete": incomplete}
        except BenchError:
            name = adapter.callers_requalified(symbol, payload, definition)
            if name is None or name in asked:
                raise
            asked.add(name)
            payload = ask(name)


def _serena_name(name_path: str) -> str:
    # `Group/invoke[1]` is the second overload of invoke.
    return re.sub(r"\[\d+\]$", "", name_path.rsplit("/", 1)[-1])


def callers_projection(
    tool: str,
    symbol: str,
    value: object,
    *,
    custom_spec: dict | None = None,
    files: list[str] | None = None,
    root: Path | None = None,
) -> tuple[set[tuple[str, str]], bool, dict]:
    """Function-level direct callers as (file, name), whether the answer was
    capped, and what was set aside. Unknown schemas fail, never imply absence.

    A call at module level has no calling function. Every tool that reports one gets
    it set aside, whatever it names the row."""
    value = unwrap(value)
    if custom_spec is not None:
        rows, incomplete = _custom_projection(tool, value, custom_spec, cap_limit=CALLERS_LIMIT)
        return rows, incomplete, {}
    if tool == "devmap" and isinstance(value, dict) and "items" in value:
        if value.get("resolution") != "Available":
            raise BenchError("DevMap impact resolution is not Available")
        rows, other = set(), 0
        for item in value["items"]:
            if item["edge_kind"] == "Calls" and item["target_symbol"].rsplit("::", 1)[-1].rsplit(".", 1)[-1] == symbol:
                if item["source_symbol"] == item["source_file"]:
                    other += 1
                    continue
                rows.add((item["source_file"], item["source_symbol"].rsplit("::", 1)[-1].rsplit(".", 1)[-1]))
            else:
                other += 1
        namesakes = value.get("unresolved_namesakes") or {}
        return rows, bool(value["truncated"] or value.get("hidden")), {
            "non_call_edges": other, "unresolved_namesake_sites": len(namesakes.get("sites") or [])}
    if tool == "codegraph" and isinstance(value, dict) and isinstance(value.get("callers"), list):
        callable_kinds = {"function", "method"}
        rows = {(row["filePath"], row["name"]) for row in value["callers"] if row["kind"] in callable_kinds}
        other = sum(row["kind"] not in callable_kinds for row in value["callers"])
        return rows, len(value["callers"]) >= CALLERS_LIMIT, {"non_function_rows": other}
    if tool == "codegraph" and isinstance(value, dict) and isinstance(value.get("native_text"), str):
        lines = value["native_text"].strip().splitlines()
        header = re.match(r"^\*\*Callers of .+ \((\d+) found\)\*\*$", lines[0]) if lines else None
        several = bool(lines) and re.match(r"^\*\*Callers of .+ — \d+ distinct definitions \(.*\)\*\*$", lines[0])
        if header is None and not several:
            raise BenchError(f"unrecognized codegraph callers text: {lines[:1]!r}")
        rows, other, listed = set(), 0, 0
        for line in filter(None, lines[1:]):
            # One section per definition; the CLI returns the same callers in one list.
            if several and (line == "- (no callers)" or re.match(r"^\*\*.+\*\* \(\w+\) — \S+:\d+$", line)):
                continue
            match = re.match(r"^- (\S+) \((\w+)\) - (\S+?):\d+(?:, \d+)*(?: — .*)?$", line)
            if match is None:
                raise BenchError(f"malformed codegraph caller line: {line!r}")
            listed += 1
            if match[2] in ("function", "method"):
                rows.add((match[3], match[1]))
            else:
                other += 1
        incomplete = listed >= CALLERS_LIMIT if header is None else listed < int(header[1])
        return rows, incomplete, {"non_function_rows": other}
    if tool == "cbm" and isinstance(value, dict):
        nested = value.get("callers")
        if isinstance(nested, dict) and isinstance(nested.get("groups"), list):
            # trace_path groups callers by qualified-name prefix and names no file.
            columns = nested.get("cols") or []
            if "name" not in columns or "hop" not in columns:
                raise BenchError("CBM callers projection lacks name or hop column")
            name_col, hop_col = columns.index("name"), columns.index("hop")
            rows, transitive, other = set(), 0, 0
            for group in nested["groups"]:
                direct = [row for row in group["rows"] if row[hop_col] == 1]
                transitive += len(group["rows"]) - len(direct)
                for row in direct:
                    try:
                        path, module = (group["file"], False) if group.get("file") else locate_caller(
                            group["qn_prefix"], row[name_col], files or [], root)
                    except ValueError as exc:
                        raise BenchError(str(exc)) from exc
                    if module:
                        other += 1
                    else:
                        rows.add((path, row[name_col]))
            incomplete = bool(value.get("next_cursor") or value.get("next") or value.get("has_more"))
            return rows, incomplete, {"transitive_rows": transitive, "non_function_rows": other}
        if isinstance(value.get("callers"), list):
            rows = set()
            for row in value["callers"]:
                if not isinstance(row, dict):
                    raise BenchError("malformed CBM caller row")
                file_path = row.get("file") if "file" in row else row.get("file_path")
                name = row.get("name") if "name" in row else row.get("symbol")
                if not isinstance(file_path, str) or not isinstance(name, str):
                    raise BenchError("CBM caller row missing file or name")
                rows.add((file_path, name.rsplit("::", 1)[-1].rsplit(".", 1)[-1]))
            return rows, bool(value.get("has_more") or len(value["callers"]) >= CALLERS_LIMIT), {}
        if "groups" in value and "cols" in value:
            columns = value["cols"]
            if not isinstance(columns, list) or "name" not in columns:
                raise BenchError("CBM callers projection lacks name column")
            col = columns.index("name")
            rows = {(group["file"], row[col].rsplit("::", 1)[-1].rsplit(".", 1)[-1])
                    for group in value["groups"] for row in group["rows"]}
            return rows, bool(value.get("has_more")), {}
    if tool == "gitnexus" and isinstance(value, dict):
        if value.get("status") == "not_found" or (
            isinstance(value.get("error"), str)
            and re.fullmatch(r"Symbol '[^'\n]+' not found", value["error"])
        ):
            raise BenchError(f"GitNexus did not find {symbol}")
        if "error" in value:
            raise BenchError(f"GitNexus callers returned error: {value['error']}")
        if value.get("status") == "found" or ("status" not in value and isinstance(value.get("incoming"), dict)):
            incoming = value.get("incoming")
            if isinstance(incoming, dict) and "calls" not in incoming and "epistemic" in value:
                return set(), False, {}  # `context` leaves out relation kinds it has none of.
            if not isinstance(incoming, dict) or not isinstance(incoming.get("calls"), list):
                raise BenchError("GitNexus callers response missing incoming.calls list")
            rows, other = set(), 0
            for row in incoming["calls"]:
                if not isinstance(row, dict):
                    raise BenchError("malformed GitNexus caller row")
                file_path, name = row.get("filePath"), row.get("name")
                if not isinstance(file_path, str) or not file_path or not isinstance(name, str) or not name:
                    raise BenchError("GitNexus caller row missing filePath or name")
                if name == file_path.rpartition("/")[2]:
                    other += 1
                    continue
                rows.add((file_path, name.rsplit("::", 1)[-1].rsplit(".", 1)[-1]))
            # `context` stops at 30 edges over all relation kinds and does not say so.
            listed = sum(len(edges) for edges in incoming.values() if isinstance(edges, list))
            return rows, bool(value.get("truncated") or listed >= 30), {"non_function_rows": other}
    if tool == "graphify" and isinstance(value, dict):
        if isinstance(value.get("native_text"), str):
            text = value["native_text"]
            stripped = text.strip()
            if re.fullmatch(r"(?:Node '[^'\n]+' not found\.?|No node found for [^\n]+|Node not found:[^\n]*)", stripped):
                raise BenchError(f"Graphify did not find {symbol}")
            lines = text.splitlines()
            if lines and re.match(rf"^Neighbors of \.?{re.escape(symbol)}(?:\(\))?:$", lines[0]):
                rows, other = set(), 0
                for line in lines[1:]:
                    if line.startswith("  --> "):
                        continue
                    match = re.match(r"^  <-- (.+) \[(\w+)\] \[[^\]]+\] at=(.+?):L\d+", line)
                    if match is None:
                        raise BenchError(f"malformed graphify neighbor line: {line!r}")
                    if match[2] == "calls" and match[1] != match[3].rpartition("/")[2]:
                        rows.add((match[3], match[1].removesuffix("()").rsplit(".", 1)[-1]))
                    else:
                        other += 1
                return rows, False, {"non_call_edges": other}
            if not lines or not re.match(rf"^Affected nodes for \.?{re.escape(symbol)}(?:\(\))?(?:\s|\:|$)", lines[0]):
                raise BenchError("graphify callers response missing expected header")
            rows, other = set(), 0
            for line in lines[1:]:
                if not line.startswith("- "):
                    continue
                m_call = re.match(r"^- ([^\s()]+)(?:\(\))? \[calls\] ([^\s:]+):L\d+(?:,L\d+)*\s*$", line)
                if m_call and m_call.group(1) != m_call.group(2).rpartition("/")[2]:
                    rows.add((m_call.group(2), m_call.group(1).rsplit("::", 1)[-1].rsplit(".", 1)[-1]))
                elif re.match(r"^- [^\s()]+(?:\(\))? \[[^\]]+\] [^\s:]+:L\d+(?:,L\d+)*\s*$", line):
                    other += 1
                else:
                    raise BenchError(f"malformed graphify affected line: {line!r}")
            return rows, False, {"non_call_edges": other}
        if isinstance(value.get("affected"), list):
            rows, other = set(), 0
            for row in value["affected"]:
                if not isinstance(row, dict) or not isinstance(row.get("file"), str) or not isinstance(row.get("name"), str):
                    raise BenchError("malformed Graphify affected row")
                if row.get("relation", "calls") == "calls":
                    rows.add((row["file"], row["name"].rsplit("::", 1)[-1].rsplit(".", 1)[-1]))
                else:
                    other += 1
            return rows, bool(value.get("truncated")), {"non_call_edges": other}
    if tool == "gortex" and isinstance(value, dict) and isinstance(value.get("edges"), list):
        rows, other = set(), 0
        top_prefix = value.get("repo_prefix") or value.get("project_id")
        node_prefix = {
            node.get("id"): node.get("repo_prefix") or node.get("project_id")
            for node in value.get("nodes") or [] if isinstance(node, dict)
        }
        for edge in value["edges"]:
            if not isinstance(edge, dict):
                raise BenchError("malformed Gortex caller edge")
            src, dst, kind = edge.get("from"), edge.get("to"), edge.get("kind")
            if not isinstance(src, str) or not isinstance(dst, str) or not isinstance(kind, str):
                raise BenchError("Gortex caller edge missing from/to/kind")
            to_sym = re.sub(r"_L\d+$", "", dst.rsplit("::", 1)[-1].rsplit(".", 1)[-1])
            if kind == "calls" and to_sym == symbol:
                if "::" not in src:
                    if not Path(src).suffix:
                        raise BenchError(f"malformed Gortex caller edge source: {src!r}")
                    other += 1  # A bare file is a call at module level.
                    continue
                raw_file, raw_sym = src.rsplit("::", 1)
                prefix = edge.get("repo_prefix") or edge.get("project_id") or node_prefix.get(src) or top_prefix
                file_path = _strip_repo_prefix(raw_file, prefix)
                # Gortex appends the line to an id shared by overloads: main_L1921.
                rows.add((file_path, re.sub(r"_L\d+$", "", raw_sym.rsplit(".", 1)[-1])))
            else:
                other += 1
        incomplete = bool(
            value.get("_truncated_by_budget")
            or value.get("truncated")
            or value.get("next_cursor")
            or value.get("has_more")
            or len(value["edges"]) >= CALLERS_LIMIT
        )
        return rows, incomplete, {"non_call_edges": other}
    if tool == "serena" and isinstance(value, dict) and all(
        isinstance(path, str) and isinstance(kinds, dict) for path, kinds in value.items()
    ):
        rows, other = set(), 0
        for path, kinds in value.items():
            for kind, refs in kinds.items():
                if not isinstance(refs, list):
                    raise BenchError("malformed Serena reference group")
                for ref in refs:
                    if not isinstance(ref, dict) or not isinstance(ref.get("name_path"), str):
                        raise BenchError("malformed Serena reference row")
                    if kind in ("Function", "Method", "Constructor"):
                        # `render/map() callback` is an arrow function passed to map().
                        name_path = re.sub(r"(?:/[^/]*\(\) callback(?:\[\d+\])?)+$", "", ref["name_path"])
                        if "() callback" in name_path:
                            other += 1
                            continue
                        rows.add((path, _serena_name(name_path)))
                    elif kind in ("Variable", "Constant") and "/" in ref["name_path"]:
                        # `Command/_parse_args/tables` is the local that takes the result.
                        rows.add((path, _serena_name(ref["name_path"].rpartition("/")[0])))
                    else:
                        other += 1
        return rows, False, {"non_function_rows": other}
    if tool == "serena" and isinstance(value, dict) and isinstance(value.get("references"), list):
        rows = set()
        for ref in value["references"]:
            if not isinstance(ref, dict) or not isinstance(ref.get("relative_path"), str):
                raise BenchError("malformed Serena reference row")
            caller_sym = ref.get("caller_symbol") if "caller_symbol" in ref else ref.get("name")
            if not isinstance(caller_sym, str) or not caller_sym:
                raise BenchError("Serena reference row missing caller_symbol")
            rows.add((ref["relative_path"], caller_sym.rsplit("::", 1)[-1].rsplit(".", 1)[-1]))
        return rows, bool(value.get("truncated") or len(value["references"]) >= CALLERS_LIMIT), {}
    if tool == "scip" and isinstance(value, dict):
        if isinstance(value.get("callers"), list):
            rows = set()
            for row in value["callers"]:
                if isinstance(row, dict) and isinstance(row.get("file"), str) and isinstance(row.get("symbol"), str):
                    rows.add((row["file"], row["symbol"].rsplit("::", 1)[-1].rsplit(".", 1)[-1]))
                elif isinstance(row, list) and len(row) >= 2 and isinstance(row[0], str) and isinstance(row[1], str):
                    rows.add((row[0], row[1].rsplit("::", 1)[-1].rsplit(".", 1)[-1]))
                else:
                    raise BenchError("malformed SCIP caller row")
            return rows, bool(value.get("truncated") or len(value["callers"]) >= CALLERS_LIMIT), {}
        if isinstance(value.get("edges"), list):
            rows = set()
            for edge in value["edges"]:
                if not isinstance(edge, dict) or not isinstance(edge.get("caller"), dict):
                    raise BenchError("malformed SCIP edge row")
                caller = edge["caller"]
                if not isinstance(caller.get("file"), str) or not isinstance(caller.get("symbol"), str):
                    raise BenchError("SCIP edge caller missing file or symbol")
                rows.add((caller["file"], caller["symbol"].rsplit("::", 1)[-1].rsplit(".", 1)[-1]))
            return rows, bool(value.get("truncated")), {}
    if tool == "codeql" and isinstance(value, dict):
        if isinstance(value.get("#select"), dict) and isinstance(value["#select"].get("tuples"), list):
            rows = set()
            for tup in value["#select"]["tuples"]:
                if not isinstance(tup, list) or len(tup) < 2 or not isinstance(tup[0], str) or not isinstance(tup[1], str):
                    raise BenchError("malformed CodeQL caller tuple")
                rows.add((tup[0], tup[1].rsplit("::", 1)[-1].rsplit(".", 1)[-1]))
            return rows, bool(value.get("truncated") or len(rows) >= CALLERS_LIMIT), {}
        if isinstance(value.get("callers"), list):
            rows = set()
            for row in value["callers"]:
                if not isinstance(row, dict) or not isinstance(row.get("file"), str) or not isinstance(row.get("symbol"), str):
                    raise BenchError("malformed CodeQL caller row")
                rows.add((row["file"], row["symbol"].rsplit("::", 1)[-1].rsplit(".", 1)[-1]))
            return rows, bool(value.get("truncated") or len(rows) >= CALLERS_LIMIT), {}
    raise BenchError(f"unrecognized {tool} callers response; native output retained")


def _normalize_pair(file_path: str, symbol: str) -> tuple[str, str]:
    return (scip_oracle.normalize_path(file_path), symbol.rsplit("::", 1)[-1].rsplit(".", 1)[-1])


def f1_score(precision: float | None, recall: float | None) -> float | None:
    if precision is None or recall is None:
        return None
    if precision + recall == 0:
        return 0.0
    return 2.0 * precision * recall / (precision + recall)


def load_scip_manifest(path: Path) -> dict:
    """Load and strictly validate a SCIP caller-truth manifest."""
    try:
        data = json.loads(path.read_text())
    except (OSError, json.JSONDecodeError) as exc:
        raise BenchError(f"failed to load SCIP manifest {path}: {exc}") from exc
    if not isinstance(data, dict) or data.get("schema") != scip_oracle.SCHEMA_VERSION:
        raise BenchError(f"unsupported SCIP manifest schema in {path}: {data.get('schema') if isinstance(data, dict) else type(data).__name__}")
    indexers = data["indexers"] if "indexers" in data else [data.get("indexer")]
    if not isinstance(indexers, list) or not indexers or not all(
        isinstance(item, dict) and re.fullmatch(r"[0-9a-f]{64}", str(item.get("sha256") or "")) for item in indexers
    ):
        raise BenchError(
            f"SCIP manifest {path} records no verified indexer digest, so nothing shows a real indexer wrote it"
        )
    edges = data.get("edges")
    if not isinstance(edges, list):
        raise BenchError(f"SCIP manifest {path} missing 'edges' list")
    for edge in edges:
        if not isinstance(edge, dict):
            raise BenchError("malformed edge entry in SCIP manifest")
        if edge.get("stratum") not in scip_oracle.STRATA:
            raise BenchError(f"invalid edge stratum in SCIP manifest: {edge.get('stratum')!r}")
        for endpoint in ("caller", "callee"):
            ep = edge.get(endpoint)
            if not isinstance(ep, dict) or not isinstance(ep.get("file"), str) or not isinstance(ep.get("symbol"), str):
                raise BenchError(f"malformed {endpoint} in SCIP manifest edge")
    return data


def score_stratified_callers(manifest_data: dict, observations: dict[str, dict]) -> dict:
    """Score normalized tool caller observations against a SCIP manifest.

    Returns overall and per-stratum (`direct`, `namesake`, `interface`)
    precision, recall, F1, capped answers, and unverified-cell counts.
    """
    expected_by_symbol: dict[str, set[tuple[str, str]]] = {}
    expected_by_stratum: dict[str, dict[str, set[tuple[str, str]]]] = {s: {} for s in scip_oracle.STRATA}
    for edge in manifest_data["edges"]:
        callee_sym = edge["callee"]["symbol"]
        caller_pair = _normalize_pair(edge["caller"]["file"], edge["caller"]["symbol"])
        stratum = edge["stratum"]
        expected_by_symbol.setdefault(callee_sym, set()).add(caller_pair)
        expected_by_stratum[stratum].setdefault(callee_sym, set()).add(caller_pair)

    # A file the indexer never covered has no truth, so a caller there is neither
    # right nor wrong.
    indexed = set(manifest_data["indexed_files"]) if manifest_data.get("indexed_files") else None

    def in_truth(rows: set[tuple[str, str]]) -> set[tuple[str, str]]:
        return rows if indexed is None else {row for row in rows if row[0] in indexed}

    # The truth leaves recursion out and some tools omit it by design, so a row saying
    # that a function calls itself is neither right nor wrong.
    itself: dict[str, set[tuple[str, str]]] = {}
    for edge in manifest_data["edges"]:
        itself.setdefault(edge["callee"]["symbol"], set()).add(
            _normalize_pair(edge["callee"]["file"], edge["callee"]["symbol"]))

    overall = {"expected": 0, "returned": 0, "true_positives": 0,
               "unverified_cells": 0, "capped_answers": 0, "outside_truth": 0}
    per_symbol: list[dict] = []

    for symbol, expected in sorted(expected_by_symbol.items()):
        obs = observations.get(symbol)
        if not obs or obs.get("status") != "measured":
            overall["unverified_cells"] += 1
            per_symbol.append({
                "symbol": symbol,
                "status": "unverified",
                "expected": len(expected),
                "error": (obs or {}).get("error", "missing observation"),
            })
            continue
        answered = {_normalize_pair(f, s) for f, s in obs["returned"]} - (itself[symbol] - expected)
        returned = in_truth(answered)
        overall["outside_truth"] += len(answered) - len(returned)
        scored = ground_truth.score(expected, returned)
        incomplete = bool(obs.get("incomplete"))
        overall["expected"] += scored["expected"]
        overall["returned"] += scored["returned"]
        overall["true_positives"] += scored["true_positives"]
        overall["capped_answers"] += int(incomplete)
        per_symbol.append({
            "symbol": symbol,
            "status": "measured",
            "incomplete": incomplete,
            "f1": f1_score(scored["precision"], scored["recall"]),
            **scored,
        })

    by_stratum: dict[str, dict] = {}
    for stratum in scip_oracle.STRATA:
        s_expected = s_returned = s_tp = s_unverified = s_capped = 0
        for symbol, expected in sorted(expected_by_stratum[stratum].items()):
            obs = observations.get(symbol)
            if not obs or obs.get("status") != "measured":
                s_unverified += 1
                continue
            returned = in_truth({_normalize_pair(f, s) for f, s in obs["returned"]} - (itself[symbol] - expected))
            hits = expected & returned
            s_expected += len(expected)
            s_returned += len(returned)
            s_tp += len(hits)
            s_capped += int(bool(obs.get("incomplete")))
        s_prec = s_tp / s_returned if s_returned else None
        s_rec = s_tp / s_expected if s_expected else None
        by_stratum[stratum] = {
            "symbols": len(expected_by_stratum[stratum]),
            "expected": s_expected,
            "returned": s_returned,
            "true_positives": s_tp,
            "precision": s_prec,
            "recall": s_rec,
            "f1": f1_score(s_prec, s_rec),
            "unverified_cells": s_unverified,
            "capped_answers": s_capped,
        }

    prec = overall["true_positives"] / overall["returned"] if overall["returned"] else None
    rec = overall["true_positives"] / overall["expected"] if overall["expected"] else None
    return {
        "status": "measured" if overall["unverified_cells"] == 0 else "partially_unverified",
        "symbols": len(expected_by_symbol),
        **overall,
        "precision": prec,
        "recall": rec,
        "f1": f1_score(prec, rec),
        "by_stratum": by_stratum,
        "per_symbol": per_symbol,
    }


def caller_check(recorder: Recorder, adapter: Adapter, arm: str, env: dict, truth: dict) -> dict:
    """Score one arm's callers answers against the generated truth."""
    if not adapter.capabilities.cli_callers or (
        not adapter.has_custom_callers_pipeline() and adapter.callers("probe") is None
    ):
        return {"arm": arm, "status": "not_measured",
                "reason": f"no callers interface verified for {adapter.tool} in this harness"}
    per_symbol, totals = [], {"expected": 0, "returned": 0, "true_positives": 0}
    capped = unverified = 0
    for symbol, rows in truth["callers"].items():
        expected = {tuple(row) for row in rows}
        if adapter.has_custom_callers_pipeline():
            res = adapter.execute_callers_pipeline(symbol, recorder, f"{arm}-callers-{symbol}", env)
            if not res.get("ok"):
                unverified += 1
                per_symbol.append({"symbol": symbol, "status": "unverified", "error": res.get("error", "pipeline failed")})
                continue
            raw_payload = res["payload"]
            native_ref = (res.get("record") or {}).get("stdout", "")
        else:
            sample = recorder.command(f"{arm}-callers-{symbol}", adapter.callers(symbol), adapter.root, env)
            native_ref = sample["stdout"]
            try:
                raw_payload = recorder.read_output(sample, adapter.tool)
            except (BenchError, ValueError, KeyError, TypeError) as exc:
                unverified += 1
                per_symbol.append({"symbol": symbol, "status": "unverified", "error": str(exc),
                                   "native": native_ref})
                continue
        try:
            returned, incomplete, set_aside = callers_projection(
                adapter.tool,
                symbol,
                raw_payload,
                custom_spec=adapter.custom_spec,
                files=adapter.source_files(), root=adapter.root,
            )
        except (BenchError, ValueError, KeyError, TypeError) as exc:
            unverified += 1
            per_symbol.append({"symbol": symbol, "status": "unverified", "error": str(exc),
                               "native": native_ref})
            continue
        scored = ground_truth.score(expected, returned)
        capped += incomplete
        per_symbol.append({"symbol": symbol, "incomplete": incomplete, "native": native_ref,
                           **set_aside, **scored})
        for key in totals:
            totals[key] += scored[key]
    return {"arm": arm, "status": "measured" if not unverified else "partially_unverified",
            "symbols": len(truth["callers"]), "unverified_symbols": unverified, "capped_answers": capped,
            **totals,
            "precision": totals["true_positives"] / totals["returned"] if totals["returned"] else None,
            "recall": totals["true_positives"] / totals["expected"] if totals["expected"] else None,
            "per_symbol": per_symbol}


def counterbalanced_orders(arms: list[str], rounds: int) -> list[list[str]]:
    """One arm order per round: a rotated Latin square, every other block
    reversed. Over each block of len(arms) rounds every arm takes every position
    once; reversing alternate blocks also cancels a linear drift, which for two
    arms is the ABBA design. A partial block cannot balance, so it is refused."""
    count = len(arms)
    if count == 0:
        raise BenchError("no arms configured")
    if rounds <= 0 or rounds % count:
        raise BenchError(f"rounds ({rounds}) must be a positive multiple of the arm count ({count}) "
                         "so every arm takes every position equally often")
    orders = []
    for block in range(rounds // count):
        rotations = [arms[shift:] + arms[:shift] for shift in range(count)]
        orders.extend(reversed(rotations) if block % 2 else rotations)
    return orders


def run_rounds(orders: list[list[str]], step) -> list[list[str]]:
    """Call step(arm, round, position) in schedule order; return the order
    actually executed, so the record proves what ran rather than what was planned."""
    executed = []
    for round_index, order in enumerate(orders):
        executed.append([])
        for position, arm in enumerate(order):
            step(arm, round_index, position)
            executed[-1].append(arm)
    return executed


def _quantile(sorted_values: list[float], q: float) -> float:
    if not sorted_values:
        raise ValueError("cannot compute quantile of empty sequence")
    if len(sorted_values) == 1:
        return sorted_values[0]
    pos = q * (len(sorted_values) - 1)
    lo = int(pos)
    hi = min(lo + 1, len(sorted_values) - 1)
    frac = pos - lo
    return sorted_values[lo] * (1.0 - frac) + sorted_values[hi] * frac


def bootstrap_median_ci(
    values: list[float],
    *,
    resamples: int = 2000,
    ci_level: float = 0.95,
    seed: int = 20261007,
) -> list[float] | None:
    """Deterministic percentile bootstrap confidence interval for the median."""
    if not values:
        return None
    if len(values) == 1:
        return [values[0], values[0]]
    rng = random.Random(seed)
    n = len(values)
    medians = sorted(
        statistics.median(rng.choices(values, k=n))
        for _ in range(resamples)
    )
    alpha = (1.0 - ci_level) / 2.0
    return [_quantile(medians, alpha), _quantile(medians, 1.0 - alpha)]


def compute_noise_floor(
    aa_samples: list[dict] | tuple[list[float], list[float]],
    *,
    resamples: int = 2000,
    ci_level: float = 0.95,
    seed: int = 20261007,
) -> dict:
    """Compute minimum detectable effect (noise floor) from A/A calibration repeats."""
    if isinstance(aa_samples, tuple):
        group_a, group_b = list(aa_samples[0]), list(aa_samples[1])
    else:
        verified = [s for s in aa_samples if s.get("verified")]
        tagged_a = [s["wall_ms"] for s in verified if s.get("aa_group") == "a1"]
        tagged_b = [s["wall_ms"] for s in verified if s.get("aa_group") == "a2"]
        if tagged_a or tagged_b:
            group_a, group_b = tagged_a, tagged_b
        else:
            group_a = [s["wall_ms"] for idx, s in enumerate(verified) if idx % 2 == 0]
            group_b = [s["wall_ms"] for idx, s in enumerate(verified) if idx % 2 == 1]

    if not group_a or not group_b:
        return {
            "status": "uncalibrated",
            "aa_n": [len(group_a), len(group_b)],
            "mde_ms": None,
            "mde_pct": None,
            "ci95_diff_ms": None,
            "ci_level": ci_level,
            "resamples": resamples,
        }

    rng = random.Random(seed)
    na, nb = len(group_a), len(group_b)
    diffs = sorted(
        statistics.median(rng.choices(group_b, k=nb)) - statistics.median(rng.choices(group_a, k=na))
        for _ in range(resamples)
    )
    abs_diffs = sorted(abs(d) for d in diffs)
    alpha = (1.0 - ci_level) / 2.0
    mde_ms = _quantile(abs_diffs, ci_level)
    base_med = statistics.median(group_a)
    mde_pct = (mde_ms / base_med * 100.0) if base_med > 0 else None
    return {
        "status": "calibrated",
        "aa_n": [na, nb],
        "mde_ms": mde_ms,
        "mde_pct": mde_pct,
        "ci95_diff_ms": [_quantile(diffs, alpha), _quantile(diffs, 1.0 - alpha)],
        "ci_level": ci_level,
        "resamples": resamples,
    }


def classify_latency_difference(
    baseline_values: list[float],
    candidate_values: list[float],
    noise_floor: dict | None,
    *,
    load_gate_passed: bool = True,
    resamples: int = 2000,
    ci_level: float = 0.95,
    seed: int = 20261007,
) -> dict:
    """Classify candidate vs baseline latency difference against CI and noise floor."""
    if not load_gate_passed:
        return {"verdict": "unverified", "reason": "load_gate_failed",
                "delta_ms": None, "delta_pct": None, "ci95_delta_ms": None}
    if not baseline_values or not candidate_values:
        return {"verdict": "unverified", "reason": "insufficient_samples",
                "delta_ms": None, "delta_pct": None, "ci95_delta_ms": None}

    base_med = statistics.median(baseline_values)
    cand_med = statistics.median(candidate_values)
    delta_ms = cand_med - base_med
    delta_pct = (delta_ms / base_med * 100.0) if base_med > 0 else None

    rng = random.Random(seed)
    nb, nc = len(baseline_values), len(candidate_values)
    diffs = sorted(
        statistics.median(rng.choices(candidate_values, k=nc)) - statistics.median(rng.choices(baseline_values, k=nb))
        for _ in range(resamples)
    )
    alpha = (1.0 - ci_level) / 2.0
    ci_low, ci_high = _quantile(diffs, alpha), _quantile(diffs, 1.0 - alpha)

    mde_ms = (noise_floor or {}).get("mde_ms")
    if ci_low <= 0.0 <= ci_high:
        verdict, reason = "indistinguishable", "ci_crosses_zero"
    elif mde_ms is not None and abs(delta_ms) <= mde_ms:
        verdict, reason = "indistinguishable", "within_noise_floor"
    elif delta_ms < 0.0:
        verdict, reason = "faster", "exceeds_noise_floor_and_ci"
    else:
        verdict, reason = "slower", "exceeds_noise_floor_and_ci"

    return {
        "verdict": verdict,
        "reason": reason,
        "baseline_median_ms": base_med,
        "candidate_median_ms": cand_med,
        "delta_ms": delta_ms,
        "delta_pct": delta_pct,
        "ci95_delta_ms": [ci_low, ci_high],
        "noise_floor_mde_ms": mde_ms,
    }


def summarize_latency(
    samples: list[dict],
    *,
    bootstrap_resamples: int = 2000,
    ci_level: float = 0.95,
    seed: int = 20261007,
    group_by_repo: bool | None = None,
) -> dict:
    """Per arm and scenario (grouped by repository when multiple repositories are present):
    n, min, median, max, bootstrapped 95% CI over verified samples only, the failures
    beside them, and the same split by position."""
    if group_by_repo is None:
        repos = {s["repository"] for s in samples if s.get("repository")}
        by_repo = len(repos) > 1
    else:
        by_repo = group_by_repo
    summary: dict[str, dict] = {}
    for sample in samples:
        repo = sample.get("repository")
        cell_key = (
            f"{repo}/{sample['arm']}/{sample['scenario']}"
            if by_repo and repo
            else f"{sample['arm']}/{sample['scenario']}"
        )
        cell = summary.setdefault(cell_key,
                                  {"verified_ms": [], "failed": 0, "by_position": {},
                                   "instructions": []})
        if not sample["verified"]:
            cell["failed"] += 1
            continue
        cell["verified_ms"].append(sample["wall_ms"])
        cell["by_position"].setdefault(str(sample["position"]), []).append(sample["wall_ms"])
        if sample.get("instructions_retired") is not None:
            cell["instructions"].append(float(sample["instructions_retired"]))

    def stats(values: list[float]) -> dict:
        if not values:
            return {"n": 0, "min_ms": None, "median_ms": None, "max_ms": None, "ci95_ms": None}
        return {
            "n": len(values),
            "min_ms": min(values),
            "median_ms": statistics.median(values),
            "max_ms": max(values),
            "ci95_ms": bootstrap_median_ci(values, resamples=bootstrap_resamples,
                                           ci_level=ci_level, seed=seed),
        }

    result = {}
    for key, cell in sorted(summary.items()):
        entry = {
            **stats(cell["verified_ms"]),
            "failed": cell["failed"],
            "by_position": {position: stats(values) for position, values in sorted(cell["by_position"].items())},
        }
        if cell["instructions"]:
            instr = cell["instructions"]
            entry["instructions_retired"] = {
                "n": len(instr),
                "min": min(instr),
                "median": statistics.median(instr),
                "max": max(instr),
                "ci95": bootstrap_median_ci(instr, resamples=bootstrap_resamples,
                                            ci_level=ci_level, seed=seed),
            }
        result[key] = entry
    return result


def bench_env(state: Path, tool: str | None = None) -> dict:
    """Build an isolated per-arm environment so cold runs remain cold across all peers."""
    env = {key: value for key, value in os.environ.items() if key in (
        "PATH", "HOME", "TMPDIR", "LANG", "LC_ALL", "USER", "LOGNAME", "SystemRoot")}
    env.update({
        "XDG_CONFIG_HOME": str(state / "config"),
        "XDG_CACHE_HOME": str(state / "cache"),
        "XDG_DATA_HOME": str(state / "data"),
        "CBM_CACHE_DIR": str(state / "cbm"),
        "GITNEXUS_HOME": str(state / "gitnexus-home"),
        "GRAPHIFY_HOME": str(state / "graphify"),
        "GORTEX_HOME": str(state / "gortex"),
        "SERENA_HOME": str(state / "serena"),
        "AIDER_CACHE_DIR": str(state / "aider"),
        "SCIP_CACHE_DIR": str(state / "scip"),
        "CODEQL_HOME": str(state / "codeql"),
        "SEMGREP_SEND_METRICS": "off",
        "SEMGREP_VERSION_CACHE_PATH": str(state / "semgrep" / "version"),
        "DO_NOT_TRACK": "1",
        "NO_COLOR": "1",
        "CODEGRAPH_MCP_TOOLS": "search,callers",
    })
    if tool is not None and tool in PEER_REGISTRY and PEER_REGISTRY[tool].env_overrides is not None:
        env.update(PEER_REGISTRY[tool].env_overrides(state))
    return env


def clone_revision(out: Path, repo: dict, root: Path, state: Path) -> None:
    run(["git", "clone", "--quiet", "--no-hardlinks", "--no-checkout", repo["path"], str(root)], cwd=out)
    run(["git", "-c", "core.hooksPath=/dev/null", "checkout", "--quiet", "--detach", repo["revision"]], cwd=root)
    actual_revision = run(["git", "rev-parse", "HEAD"], cwd=root).stdout.strip()
    resolved_revision = run(["git", "rev-parse", repo["revision"] + "^{commit}"], cwd=Path(repo["path"])).stdout.strip()
    if actual_revision != resolved_revision:
        raise BenchError("clone revision differs from resolved source commit")
    save(state / "revision.json", {"actual": actual_revision, "source": resolved_revision})


def edit_latency(args: argparse.Namespace, config: dict, out: Path, recorder: Recorder) -> int:
    """Interleaved, counterbalanced one-file edit latency, plus the caller check.

    Every arm indexes its own clone of the same revision with the same planted
    fixtures. Each round, in that round's counterbalanced order, every arm edits
    one file, rebuilds, and must find the new symbol; then restores, rebuilds,
    and must no longer find it. Only verified samples are timed."""
    custom_peers = validate_custom_peers(config, require_search=True)
    arms = [(key, tool) for key, tool in ARMS if config.get(key)]
    arms.extend((name, name) for name in custom_peers)
    skipped = [key for key, _ in ARMS if not config.get(key)]
    names = [key for key, _ in arms]
    binary_paths = {key: (custom_peers[key]["binary"] if key in custom_peers else config[key]) for key in names}
    low, high = EDIT_LATENCY_REPEAT
    if not low <= args.repeat <= high:
        raise BenchError(f"edit-latency repeat must be between {low} and {high}")
    orders = counterbalanced_orders(names, args.repeat)
    identities = {key: binary_identity(binary_paths[key]) for key in names}
    save(out / "binaries.json", identities)
    planted = ground_truth.truth(args.seed)
    save(out / "ground_truth.json", planted)
    samples: list[dict] = []
    report: dict = {"mode": "edit-latency", "repeat": args.repeat, "seed": args.seed,
                    "arms": names, "skipped_arms": skipped, "repositories": []}
    for repo in config["repositories"]:
        name = repo["name"]
        if not re.fullmatch(r"[a-z0-9_-]{1,40}", name):
            raise BenchError("repository name must be a safe directory component")
        with run_at_exit() as cleanup:
            adapters, envs, baselines = {}, {}, {}
            caller_results, cold_failed = [], []
            for key, tool in arms:
                prefix = f"{name}-{key}"
                state = out / prefix
                state.mkdir()
                root = state / "repo"
                clone_revision(out, repo, root, state)
                ground_truth.generate(root, args.seed)
                run(["git", "add", "--", *sorted({Path(p).parts[0] for p in ground_truth.sources(args.seed)})], cwd=root)
                baselines[key] = manifest(root)
                save(state / "source-manifest.json", baselines[key])
                cbm_persistence = _resolve_cbm_persistence(args, config)
                env = bench_env(state, tool)
                adapter = Adapter(tool, binary_paths[key], root, state, prefix,
                                  custom_spec=custom_peers.get(key), cbm_persistence=cbm_persistence,
                                  language=repo.get("language"))
                if tool == "devmap":
                    paths = recorder.command(prefix + "-paths", [adapter.binary, "--json", "paths", str(root)], root, env)
                    locations = recorder.read(paths)
                    if locations["root"] != str(root):
                        raise BenchError("DevMap resolved a different repository")
                    adapter.db = Path(locations["db_path"])
                started = adapter.start(recorder, env, prefix)
                cleanup.append(lambda a=adapter, e=env, p=prefix: a.stop(recorder, e, p))
                if not started:
                    cold_failed.append(key)
                    continue
                cold = recorder.command(prefix + "-cold", adapter.build(True), root, env)
                if not cold["ok"]:
                    cold_failed.append(key)
                    continue
                if tool == "cbm" and cbm_persistence:
                    store_bytes = measure_cbm_store_bytes(root, state)
                    save(state / "cbm-store-size.json", store_bytes)
                    cold["store_size_bytes"] = store_bytes["total_bytes"]
                    cold["store_size_detail"] = store_bytes
                    report.setdefault("store_sizes", {})[prefix] = store_bytes
                caller_results.append(caller_check(recorder, adapter, key, env, planted))
                adapters[key], envs[key] = adapter, env
            if set(baselines) != set(names) or len({json.dumps(b) for b in baselines.values()}) != 1:
                raise BenchError(f"corpus bytes differ across arm clones: {name}")
            live_orders = [[arm for arm in order if arm in adapters] for order in orders]
            if cold_failed:
                # A schedule with a missing arm no longer balances; say so rather
                # than letting the surviving arms' numbers read as counterbalanced.
                report.setdefault("unbalanced", []).append({"repository": name, "cold_failed": cold_failed})
            probe_rel = ground_truth.module_path("python", 0)
            probe_dir = str(Path(probe_rel).parent)

            def step(arm: str, round_index: int, position: int) -> None:
                adapter, env = adapters[arm], envs[arm]
                probe = adapter.root / probe_rel
                original = probe.read_bytes()
                symbol = f"gt_python_edit_r{round_index}"
                load = os.getloadavg()
                try:
                    probe.write_bytes(original + f"\n\ndef {symbol}():\n    return gt_python_leaf_0()\n".encode())
                    for scenario, expected in (("edit", {(probe_rel, symbol)}), ("restore", set())):
                        if scenario == "restore":
                            probe.write_bytes(original)
                        update = recorder.command(f"{name}-{arm}-{scenario}", adapter.build(), adapter.root, env)
                        path_prefix = probe_dir if scenario == "restore" and probe_dir != "." else None
                        check = recorder.command(
                            f"{name}-{arm}-check-{scenario}",
                            adapter.search(symbol, path_prefix=path_prefix),
                            adapter.root,
                            env,
                        )
                        try:
                            checked = qualify_search(
                                check,
                                adapter.tool,
                                recorder.read_output(check, adapter.tool),
                                expected,
                                custom_spec=adapter.custom_spec,
                            )
                        except (BenchError, ValueError) as exc:
                            checked = {"passed": False, "error": str(exc)}
                        verified = bool(update["ok"] and checked.get("passed") is True)
                        update.update({"repository": name, "arm": arm, "tool": adapter.tool, "scenario": scenario,
                                       "round": round_index, "position": position, "loadavg": load,
                                       "verified": verified,
                                       "semantic_status": "passed" if verified else "unverified"})
                        samples.append({key: update[key] for key in ("repository", "arm", "scenario", "round",
                                                                     "position", "wall_ms", "verified", "loadavg",
                                                                     "measurement_id")})
                finally:
                    probe.write_bytes(original)

            verifications = {}
            guards = [source_guard(adapters[key].root, baselines[key], out / f"{name}-{key}") for key in adapters]
            for guard in guards:
                guard.__enter__()
            try:
                executed = run_rounds(live_orders, step)
            finally:
                for key, guard in zip(list(adapters), guards):
                    try:
                        guard.__exit__(None, None, None)
                        verifications[key] = "unchanged"
                    except BenchError as exc:
                        verifications[key] = str(exc)
            if executed != live_orders:
                raise BenchError("executed order differs from the planned schedule")
            report["repositories"].append({"name": name, "planned_orders": live_orders, "executed_orders": executed,
                                           "source_verification": verifications, "callers": caller_results})
            recorder.checkpoint()
            print(f"{name} edit-latency complete", flush=True)
    report["summary"] = summarize_latency(samples, group_by_repo=len(report["repositories"]) > 1)
    save(out / "samples.json", samples)
    save(out / "edit-latency.json", report)
    final = {key: binary_identity(binary_paths[key]) for key in names}
    save(out / "binaries-after.json", final)
    changed = [key for key in names if identities[key]["sha256"] != final[key]["sha256"]]
    if changed:
        raise BenchError(f"executable changed during campaign: {changed}; timings invalid")
    if any(value != "unchanged" for repo in report["repositories"] for value in repo["source_verification"].values()):
        raise BenchError("a corpus changed during the edit-latency rounds; timings invalid")
    return 0


def _not_supported_accuracy_cell(tool: str, transport: str, reason: str) -> dict:
    return {
        "status": "not_supported",
        "reason": reason,
        "symbols": 0,
        "expected": 0,
        "returned": 0,
        "true_positives": 0,
        "unverified_cells": 0,
        "capped_answers": 0,
        "precision": None,
        "recall": None,
        "f1": None,
        "by_stratum": {
            stratum: {
                "symbols": 0, "expected": 0, "returned": 0, "true_positives": 0,
                "precision": None, "recall": None, "f1": None,
                "unverified_cells": 0, "capped_answers": 0,
            }
            for stratum in scip_oracle.STRATA
        },
        "per_symbol": [],
    }


def accuracy_mode(args: argparse.Namespace, config: dict, out: Path, recorder: Recorder) -> int:
    """SCIP-verified caller accuracy across configured PEER_REGISTRY peers and custom_peers over CLI and MCP."""
    custom_peers = validate_custom_peers(config)
    configured_tools = [tool for tool in PEER_REGISTRY if config.get(tool) and tool not in custom_peers] + list(custom_peers)
    skipped_tools = [tool for tool in PEER_REGISTRY if not config.get(tool) and tool not in custom_peers]
    if not configured_tools:
        raise BenchError(f"accuracy mode requires at least one configured peer from {list(PEER_REGISTRY)} or custom_peers")
    binary_paths = {tool: (custom_peers[tool]["binary"] if tool in custom_peers else config[tool]) for tool in configured_tools}
    identities = {tool: binary_identity(binary_paths[tool]) for tool in configured_tools}
    save(out / "binaries.json", identities)

    default_manifest_path = args.manifest or (Path(config["scip_manifest"]) if config.get("scip_manifest") else None)
    report: dict = {
        "mode": "accuracy",
        "tools": configured_tools,
        "skipped_tools": skipped_tools,
        "repositories": [],
    }
    summary_rows: dict[str, dict] = {}
    oracles: dict[str, list[dict]] = {}

    for repo in config["repositories"]:
        name = repo["name"]
        if not re.fullmatch(r"[a-z0-9_-]{1,40}", name):
            raise BenchError("repository name must be a safe directory component")
        repo_manifest_path = Path(repo["scip_manifest"]) if repo.get("scip_manifest") else default_manifest_path
        if repo_manifest_path is None:
            raise BenchError(f"accuracy mode requires --manifest or scip_manifest for repository {name}")
        scip_manifest = load_scip_manifest(repo_manifest_path)
        if len(scip_manifest.get("repositories") or []) > 1:
            raise BenchError(
                f"{repo_manifest_path} merges several repositories, so {name} would be asked about functions it does "
                "not have; point its scip_manifest at the per-repository file scip_oracle.py writes beside it")
        oracles[name] = [
            {key: indexer.get(key) for key in ("name", "version", "sha256")}
            for indexer in scip_manifest.get("indexers") or [scip_manifest["indexer"]]
        ]
        callee_symbols = sorted({edge["callee"]["symbol"] for edge in scip_manifest["edges"]})
        definitions = {edge["callee"]["symbol"]: (edge["callee"]["file"], edge["callee"]["line"])
                       for edge in scip_manifest["edges"]}

        repo_entry: dict = {
            "name": name,
            "manifest": str(repo_manifest_path),
            "manifest_counts": scip_manifest.get("counts") or {},
            "results": {},
        }
        corpus_baseline: list[dict] | None = None

        for tool in configured_tools:
            prefix = f"{name}-{tool}"
            state = out / prefix
            state.mkdir()
            root = state / "repo"
            clone_revision(out, repo, root, state)
            baseline = manifest(root)
            if corpus_baseline is not None and baseline != corpus_baseline:
                raise BenchError(f"corpus bytes differ across tool clones: {name}")
            corpus_baseline = baseline
            save(state / "source-manifest.json", baseline)
            cbm_persistence = _resolve_cbm_persistence(args, config)
            env = bench_env(state, tool)
            adapter = Adapter(tool, binary_paths[tool], root, state, prefix,
                              custom_spec=custom_peers.get(tool), cbm_persistence=cbm_persistence,
                              language=repo.get("language"))
            caps = adapter.capabilities

            with source_guard(root, baseline, state), run_at_exit() as cleanup:
                if not caps.cli_callers and not caps.mcp_server:
                    cli_score = _not_supported_accuracy_cell(tool, "cli", f"{tool} does not expose a CLI callers interface")
                    mcp_score = _not_supported_accuracy_cell(tool, "mcp", f"{tool} does not expose a persistent MCP server")
                    repo_entry["results"][tool] = {"cli": cli_score, "mcp": mcp_score}
                    summary_rows[f"{name}/{tool}/cli"] = {k: v for k, v in cli_score.items() if k != "per_symbol"}
                    summary_rows[f"{name}/{tool}/mcp"] = {k: v for k, v in mcp_score.items() if k != "per_symbol"}
                    recorder.checkpoint()
                    continue

                if tool == "devmap":
                    paths = recorder.command(prefix + "-paths", [adapter.binary, "--json", "paths", str(root)], root, env)
                    locations = recorder.read(paths)
                    if locations["root"] != str(root):
                        raise BenchError("DevMap resolved a different repository")
                    adapter.db = Path(locations["db_path"])
                adapter.start(recorder, env, prefix)
                cleanup.append(lambda a=adapter, e=env, p=prefix: a.stop(recorder, e, p))
                build_argv = adapter.build(True)
                cold = recorder.command(prefix + "-cold", build_argv, root, env) if build_argv is not None else {"ok": True}
                if not cold["ok"]:
                    unverified = {sym: {"status": "unverified", "error": "cold index failed"} for sym in callee_symbols}
                    cli_score = (
                        score_stratified_callers(scip_manifest, unverified)
                        if caps.cli_callers
                        else _not_supported_accuracy_cell(tool, "cli", f"{tool} does not expose a CLI callers interface")
                    )
                    mcp_score = (
                        score_stratified_callers(scip_manifest, unverified)
                        if caps.mcp_server
                        else _not_supported_accuracy_cell(tool, "mcp", f"{tool} does not expose a persistent MCP server")
                    )
                    repo_entry["results"][tool] = {"cli": cli_score, "mcp": mcp_score}
                    summary_rows[f"{name}/{tool}/cli"] = {k: v for k, v in cli_score.items() if k != "per_symbol"}
                    summary_rows[f"{name}/{tool}/mcp"] = {k: v for k, v in mcp_score.items() if k != "per_symbol"}
                    continue
                if tool == "cbm" and cbm_persistence:
                    cbm_store = measure_cbm_store_bytes(root, state)
                    save(state / "cbm-store-size.json", cbm_store)
                    cold["store_size_bytes"] = cbm_store["total_bytes"]
                    cold["store_size_detail"] = cbm_store
                    repo_entry.setdefault("store_sizes", {})[tool] = cbm_store

                # 1. CLI callers pass (gated by capability)
                if not caps.cli_callers:
                    cli_score = _not_supported_accuracy_cell(tool, "cli", f"{tool} does not expose a CLI callers interface")
                else:
                    cli_obs: dict[str, dict] = {}
                    for symbol in callee_symbols:
                        if adapter.has_custom_callers_pipeline():
                            try:
                                pipe_res = adapter.execute_callers_pipeline(
                                    symbol, recorder, f"{prefix}-cli-callers-{symbol}", env
                                )
                                if not pipe_res.get("ok"):
                                    cli_obs[symbol] = {"status": "unverified", "error": pipe_res.get("error", "pipeline failed")}
                                    continue
                                returned, incomplete, _ = callers_projection(
                                    tool,
                                    symbol,
                                    pipe_res["payload"],
                                    custom_spec=adapter.custom_spec,
                                    files=adapter.source_files(), root=adapter.root,
                                )
                                cli_obs[symbol] = {"status": "measured", "returned": returned, "incomplete": incomplete}
                            except (BenchError, ValueError, KeyError, TypeError, OSError) as exc:
                                cli_obs[symbol] = {"status": "unverified", "error": str(exc)}
                            continue
                        if adapter.callers(symbol) is None:
                            cli_obs[symbol] = {"status": "unverified", "error": f"no CLI callers command for {tool}"}
                            continue
                        def ask_cli(name: str) -> object:
                            sample = recorder.command(
                                f"{prefix}-cli-callers-{symbol}", adapter.callers(name), root, env)
                            return recorder.read_output(sample, tool)

                        try:
                            cli_obs[symbol] = ask_callers(adapter, symbol, definitions[symbol], ask_cli)
                        except (BenchError, ValueError, KeyError, TypeError) as exc:
                            cli_obs[symbol] = {"status": "unverified", "error": str(exc)}
                    cli_score = score_stratified_callers(scip_manifest, cli_obs)

                # 2. Persistent MCP callers pass (gated by capability)
                server_argv = adapter.server()
                if not caps.mcp_server or server_argv is None:
                    mcp_score = _not_supported_accuracy_cell(tool, "mcp", f"{tool} does not expose a persistent MCP server")
                else:
                    mcp_obs: dict[str, dict] = {}
                    session = MCP(server_argv, root, env, state / "mcp.stderr")
                    started = session.started
                    try:
                        startup = session.initialize()
                        save(state / "mcp-schema.json", startup)
                        recorder.record({"label": prefix + "-mcp-startup", "ok": True,
                                         "wall_ms": (time.perf_counter() - started) * 1000})
                        def ask_mcp(name: str) -> object:
                            before = time.perf_counter()
                            call_spec = adapter.callers_call(name)
                            if call_spec is None:
                                raise BenchError(f"no MCP callers call defined for {tool}")
                            call_name, call_args = call_spec
                            if tool == "devmap" and call_name == "devmap_impact":
                                schema_props = (
                                    (session.tools.get(call_name) or {})
                                    .get("inputSchema", {})
                                    .get("properties", {})
                                )
                                if "target" in schema_props and "symbol" not in schema_props and "symbol" in call_args:
                                    call_args = {**call_args, "target": call_args["symbol"]}
                                    del call_args["symbol"]
                            found_call = adapter.search_call(name)
                            if found_call and adapter.plugin and type(adapter.plugin).callers_mcp_after_search \
                                    is not PeerAdapterPlugin.callers_mcp_after_search:
                                located = adapter.callers_call_after_search(
                                    name, session.call(*found_call), definitions[symbol][0])
                                call_name, call_args = located or (call_name, call_args)
                            native = session.call(call_name, call_args)
                            elapsed = (time.perf_counter() - before) * 1000
                            raw = f"{len(recorder.records):05}-{prefix}-mcp-callers.json"
                            save(out / raw, native)
                            recorder.record({"label": f"{prefix}-mcp-callers-{symbol}", "ok": True,
                                             "wall_ms": elapsed, "native": raw,
                                             "output_bytes": (out / raw).stat().st_size})
                            return native

                        for symbol in callee_symbols:
                            try:
                                mcp_obs[symbol] = ask_callers(adapter, symbol, definitions[symbol], ask_mcp)
                            except (BenchError, ValueError, KeyError, TypeError, OSError) as exc:
                                mcp_obs[symbol] = {"status": "unverified", "error": str(exc)}
                    except (BenchError, ValueError, OSError, KeyError) as exc:
                        recorder.record({"label": prefix + "-mcp-failed", "ok": False,
                                         "wall_ms": (time.perf_counter() - started) * 1000,
                                         "error": str(exc), "semantic_status": "unverified"})
                        for symbol in callee_symbols:
                            mcp_obs.setdefault(symbol, {"status": "unverified", "error": str(exc)})
                    finally:
                        session.close()
                    mcp_score = score_stratified_callers(scip_manifest, mcp_obs)

                repo_entry["results"][tool] = {"cli": cli_score, "mcp": mcp_score}
                summary_rows[f"{name}/{tool}/cli"] = {k: v for k, v in cli_score.items() if k != "per_symbol"}
                summary_rows[f"{name}/{tool}/mcp"] = {k: v for k, v in mcp_score.items() if k != "per_symbol"}
                recorder.checkpoint()

        report["repositories"].append(repo_entry)

    save(out / "accuracy.json", report)
    save(out / "summary.json", {
        "mode": "accuracy",
        "tools": configured_tools,
        "skipped_tools": skipped_tools,
        "repositories": [r["name"] for r in report["repositories"]],
        "oracles": oracles,
        "cells": summary_rows,
    })
    final = {tool: binary_identity(binary_paths[tool]) for tool in configured_tools}
    save(out / "binaries-after.json", final)
    changed = [tool for tool in configured_tools if identities[tool]["sha256"] != final[tool]["sha256"]]
    if changed:
        raise BenchError(f"executable changed during accuracy run: {changed}; results invalid")
    return 0


def latency_mode(
    args: argparse.Namespace,
    config: dict,
    out: Path,
    recorder: Recorder,
    *,
    load_fn: Callable[[], tuple[float, float, float]] = os.getloadavg,
) -> int:
    """Decoupled latency harness with counterbalanced schedule, hard host-load gate,
    A/A noise-floor calibration, bootstrapped 95% CIs, and optional perf instructions."""
    custom_peers = validate_custom_peers(config, require_search=True)
    arms = [(key, tool) for key, tool in ARMS if config.get(key)]
    arms.extend((name, name) for name in custom_peers)
    skipped = [key for key, _ in ARMS if not config.get(key)]
    not_supported_arms = [
        tool for tool, spec in PEER_REGISTRY.items()
        if config.get(tool) and not spec.capabilities.incremental_edit and tool not in custom_peers
    ]
    names = [key for key, _ in arms]
    binary_paths = {key: (custom_peers[key]["binary"] if key in custom_peers else config[key]) for key in names}
    low, high = EDIT_LATENCY_REPEAT
    if not low <= args.repeat <= high:
        raise BenchError(f"latency repeat must be between {low} and {high}")
    aa_rounds = args.aa_rounds
    if aa_rounds < 2 or aa_rounds % 2 != 0:
        raise BenchError(f"aa-rounds ({aa_rounds}) must be an even integer >= 2 for ABBA calibration")
    max_load = float(args.max_load if args.max_load is not None else config.get("max_load", default_max_load()))
    if max_load <= 0:
        raise BenchError(f"max-load must be positive, got {max_load}")
    collect_instructions = bool(args.collect_instructions or config.get("collect_instructions", False))

    orders = counterbalanced_orders(names, args.repeat)
    identities = {key: binary_identity(binary_paths[key]) for key in names}
    save(out / "binaries.json", identities)

    samples: list[dict] = []
    aa_samples: list[dict] = []
    rejected_rounds: list[dict] = []
    report: dict = {
        "mode": "latency",
        "repeat": args.repeat,
        "aa_rounds": aa_rounds,
        "max_load": max_load,
        "collect_instructions": collect_instructions,
        "seed": args.seed,
        "arms": names,
        "skipped_arms": skipped,
        "not_supported_arms": not_supported_arms,
        "repositories": [],
    }

    for repo in config["repositories"]:
        name = repo["name"]
        if not re.fullmatch(r"[a-z0-9_-]{1,40}", name):
            raise BenchError("repository name must be a safe directory component")
        with run_at_exit() as cleanup:
            adapters, envs, baselines = {}, {}, {}
            cold_failed = []
            for key, tool in arms:
                prefix = f"{name}-{key}"
                state = out / prefix
                state.mkdir()
                root = state / "repo"
                clone_revision(out, repo, root, state)
                ground_truth.generate(root, args.seed)
                run(["git", "add", "--", *sorted({Path(p).parts[0] for p in ground_truth.sources(args.seed)})], cwd=root)
                baselines[key] = manifest(root)
                save(state / "source-manifest.json", baselines[key])
                cbm_persistence = _resolve_cbm_persistence(args, config)
                env = bench_env(state, tool)
                adapter = Adapter(tool, binary_paths[key], root, state, prefix,
                                  custom_spec=custom_peers.get(key), cbm_persistence=cbm_persistence,
                                  language=repo.get("language"))
                if tool == "devmap":
                    paths = recorder.command(prefix + "-paths", [adapter.binary, "--json", "paths", str(root)], root, env)
                    locations = recorder.read(paths)
                    if locations["root"] != str(root):
                        raise BenchError("DevMap resolved a different repository")
                    adapter.db = Path(locations["db_path"])
                started = adapter.start(recorder, env, prefix)
                cleanup.append(lambda a=adapter, e=env, p=prefix: a.stop(recorder, e, p))
                if not started:
                    cold_failed.append(key)
                    continue
                cold = recorder.command(prefix + "-cold", adapter.build(True), root, env,
                                        collect_instructions=collect_instructions)
                if not cold["ok"]:
                    cold_failed.append(key)
                    continue
                if tool == "cbm" and cbm_persistence:
                    store_bytes = measure_cbm_store_bytes(root, state)
                    save(state / "cbm-store-size.json", store_bytes)
                    cold["store_size_bytes"] = store_bytes["total_bytes"]
                    cold["store_size_detail"] = store_bytes
                    report.setdefault("store_sizes", {})[prefix] = store_bytes
                adapters[key], envs[key] = adapter, env

            if set(baselines) != set(names) or len({json.dumps(b) for b in baselines.values()}) != 1:
                raise BenchError(f"corpus bytes differ across arm clones: {name}")
            live_orders = [[arm for arm in order if arm in adapters] for order in orders]
            if cold_failed:
                report.setdefault("unbalanced", []).append({"repository": name, "cold_failed": cold_failed})
            probe_rel = ground_truth.module_path("python", 0)
            probe_dir = str(Path(probe_rel).parent)

            def measure_edit_cycle(
                arm: str,
                round_index: int,
                position: int,
                target_list: list[dict],
                *,
                tag_prefix: str = "",
                aa_group: str | None = None,
            ) -> None:
                adapter, env = adapters[arm], envs[arm]
                probe = adapter.root / probe_rel
                original = probe.read_bytes()
                symbol = f"gt_python_edit_{tag_prefix}r{round_index}"
                load = load_fn()
                try:
                    probe.write_bytes(original + f"\n\ndef {symbol}():\n    return gt_python_leaf_0()\n".encode())
                    for scenario, expected in (("edit", {(probe_rel, symbol)}), ("restore", set())):
                        if scenario == "restore":
                            probe.write_bytes(original)
                        update = recorder.command(
                            f"{name}-{arm}-{tag_prefix}{scenario}",
                            adapter.build(),
                            adapter.root,
                            env,
                            collect_instructions=collect_instructions,
                        )
                        path_prefix = probe_dir if scenario == "restore" and probe_dir != "." else None
                        check = recorder.command(
                            f"{name}-{arm}-{tag_prefix}check-{scenario}",
                            adapter.search(symbol, path_prefix=path_prefix),
                            adapter.root,
                            env,
                        )
                        try:
                            checked = qualify_search(
                                check,
                                adapter.tool,
                                recorder.read_output(check, adapter.tool),
                                expected,
                                custom_spec=adapter.custom_spec,
                            )
                        except (BenchError, ValueError) as exc:
                            checked = {"passed": False, "error": str(exc)}
                        verified = bool(update["ok"] and checked.get("passed") is True)
                        update.update({"repository": name, "arm": arm, "tool": adapter.tool, "scenario": scenario,
                                       "round": round_index, "position": position, "loadavg": load,
                                       "verified": verified,
                                       "semantic_status": "passed" if verified else "unverified"})
                        row = {key: update[key] for key in ("repository", "arm", "scenario", "round", "position",
                                                            "wall_ms", "verified", "loadavg", "measurement_id")}
                        if collect_instructions:
                            row["instructions_retired"] = update.get("instructions_retired")
                            row["instructions_status"] = update.get("instructions_status")
                        if aa_group is not None:
                            row["aa_group"] = aa_group
                        target_list.append(row)
                finally:
                    probe.write_bytes(original)

            verifications = {}
            guards = [source_guard(adapters[key].root, baselines[key], out / f"{name}-{key}") for key in adapters]
            for guard in guards:
                guard.__enter__()
            executed: list[list[str]] = []
            try:
                # 1. A/A calibration on the first live arm to establish the noise floor.
                if adapters:
                    ref_arm = next(iter(adapters))
                    aa_orders = counterbalanced_orders(["a1", "a2"], aa_rounds)
                    for aa_idx, aa_order in enumerate(aa_orders):
                        load_ok, load1 = check_host_load(max_load, load_fn)
                        if not load_ok:
                            rejected_rounds.append({
                                "phase": "aa_calibration",
                                "repository": name,
                                "round": aa_idx,
                                "load1": load1,
                                "max_load": max_load,
                            })
                            continue
                        for pos, grp in enumerate(aa_order):
                            measure_edit_cycle(ref_arm, aa_idx, pos, aa_samples,
                                               tag_prefix=f"aa_{grp}_", aa_group=grp)

                # 2. Comparative counterbalanced rounds with hard host-load gate.
                for round_index, order in enumerate(live_orders):
                    load_ok, load1 = check_host_load(max_load, load_fn)
                    if not load_ok:
                        rejected_rounds.append({
                            "phase": "comparative",
                            "repository": name,
                            "round": round_index,
                            "load1": load1,
                            "max_load": max_load,
                        })
                        continue
                    round_executed: list[str] = []
                    for position, arm in enumerate(order):
                        measure_edit_cycle(arm, round_index, position, samples)
                        round_executed.append(arm)
                    executed.append(round_executed)
            finally:
                for key, guard in zip(list(adapters), guards):
                    try:
                        guard.__exit__(None, None, None)
                        verifications[key] = "unchanged"
                    except BenchError as exc:
                        verifications[key] = str(exc)

            report["repositories"].append({
                "name": name,
                "planned_orders": live_orders,
                "executed_orders": executed,
                "source_verification": verifications,
            })
            recorder.checkpoint()

    repo_names = [r["name"] for r in report["repositories"]]
    multi_repo = len(repo_names) > 1
    noise_floor = compute_noise_floor(
        [s for s in aa_samples if s["scenario"] == "edit"],
        seed=args.seed,
    )
    cells = summarize_latency(samples, seed=args.seed, group_by_repo=multi_repo)
    load_gate_passed = len(rejected_rounds) == 0

    comparisons: dict[str, dict] = {}
    if names:
        baseline_arm = names[0]
        if multi_repo:
            for repo_name in repo_names:
                repo_noise = compute_noise_floor(
                    [s for s in aa_samples if s.get("repository") == repo_name and s["scenario"] == "edit"],
                    seed=args.seed,
                )
                repo_load_ok = not any(r.get("repository") == repo_name for r in rejected_rounds)
                for scenario in ("edit", "restore"):
                    base_vals = [
                        s["wall_ms"] for s in samples
                        if s.get("repository") == repo_name and s["arm"] == baseline_arm
                        and s["scenario"] == scenario and s["verified"]
                    ]
                    for arm in names[1:]:
                        cand_vals = [
                            s["wall_ms"] for s in samples
                            if s.get("repository") == repo_name and s["arm"] == arm
                            and s["scenario"] == scenario and s["verified"]
                        ]
                        comparisons[f"{repo_name}/{arm}_vs_{baseline_arm}/{scenario}"] = classify_latency_difference(
                            base_vals,
                            cand_vals,
                            repo_noise,
                            load_gate_passed=repo_load_ok,
                            seed=args.seed,
                        )
        else:
            for scenario in ("edit", "restore"):
                base_vals = [s["wall_ms"] for s in samples
                             if s["arm"] == baseline_arm and s["scenario"] == scenario and s["verified"]]
                for arm in names[1:]:
                    cand_vals = [s["wall_ms"] for s in samples
                                 if s["arm"] == arm and s["scenario"] == scenario and s["verified"]]
                    comparisons[f"{arm}_vs_{baseline_arm}/{scenario}"] = classify_latency_difference(
                        base_vals,
                        cand_vals,
                        noise_floor,
                        load_gate_passed=load_gate_passed,
                        seed=args.seed,
                    )

    load_gate_summary = {
        "max_load": max_load,
        "rounds_rejected": len(rejected_rounds),
        "rejected_rounds": rejected_rounds,
        "passed": load_gate_passed,
    }
    summary_payload = {
        "mode": "latency",
        "arms": names,
        "skipped_arms": skipped,
        "not_supported_arms": not_supported_arms,
        "repositories": [r["name"] for r in report["repositories"]],
        "cells": cells,
        "noise_floor": noise_floor,
        "comparisons": comparisons,
        "load_gate": load_gate_summary,
        "collect_instructions": collect_instructions,
    }
    if report.get("store_sizes"):
        summary_payload["store_sizes"] = report["store_sizes"]
    report["summary"] = summary_payload
    save(out / "samples.json", samples)
    save(out / "aa-samples.json", aa_samples)
    save(out / "latency.json", report)
    save(out / "summary.json", summary_payload)

    final = {key: binary_identity(binary_paths[key]) for key in names}
    save(out / "binaries-after.json", final)
    changed = [key for key in names if identities[key]["sha256"] != final[key]["sha256"]]
    if changed:
        raise BenchError(f"executable changed during latency run: {changed}; timings invalid")
    if any(value != "unchanged" for repo in report["repositories"] for value in repo["source_verification"].values()):
        raise BenchError("a corpus changed during the latency rounds; timings invalid")
    return 0


def _resolve_cbm_persistence(args: argparse.Namespace, config: dict) -> bool:
    if getattr(args, "no_cbm_persistence", False):
        return False
    if getattr(args, "cbm_persistence", False):
        return True
    if "cbm_persistence" in config:
        return bool(config["cbm_persistence"])
    return True


def check_adapters_mode(args: argparse.Namespace, config: dict, out: Path | None = None) -> int:
    """Run live-binary preflight checks on all configured peers in config."""
    targets = [
        (PEER_REGISTRY[tool].plugin, config[tool])
        for tool in PEER_REGISTRY
        if config.get(tool)
    ]
    if not targets:
        raise BenchError(f"--check-adapters requires at least one configured peer from {list(PEER_REGISTRY)}")
    report = run_preflight_suite(targets, timeout=float(getattr(args, "preflight_timeout", 15.0)))
    if out is not None:
        out.mkdir(parents=True, exist_ok=True)
        save(out / "preflight.json", report)
    print(json.dumps(report, indent=2))
    return 0 if report["ok"] else 1


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    raw = list(sys.argv[1:] if argv is None else argv)
    subcommand_mode: str | None = None
    if raw and raw[0] in ("accuracy", "latency"):
        subcommand_mode = raw.pop(0)

    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--config", type=Path, required=True)
    parser.add_argument("--out", type=Path, default=None)
    parser.add_argument("--repeat", type=int, default=4)
    parser.add_argument("--mode", choices=("accuracy", "latency", "campaign", "edit-latency"),
                        default=subcommand_mode or "campaign")
    parser.add_argument("--manifest", type=Path, default=None,
                        help="accuracy: path to SCIP caller-truth manifest JSON")
    parser.add_argument("--max-load", type=float, default=None,
                        help="latency: hard 1-minute host load average gate")
    parser.add_argument("--aa-rounds", type=int, default=4,
                        help="latency: even number of A/A calibration rounds for noise floor")
    parser.add_argument("--collect-instructions", action="store_true",
                        help="latency: collect retired user-space instructions via perf stat when available")
    parser.add_argument("--seed", type=int, default=20261007,
                        help="seed for bootstrap resampling and ground-truth edit probe")
    parser.add_argument("--cbm-persistence", action="store_true", default=False,
                        help="enable codebase-memory-mcp persistent store (--persistence true, default) and record store_size_bytes")
    parser.add_argument("--no-cbm-persistence", action="store_true", default=False,
                        help="disable codebase-memory-mcp persistence (--persistence false, for negative testing)")
    parser.add_argument("--check-adapters", action="store_true", default=False,
                        help="probe configured peer binaries (--version, --help flags, MCP tools/list) and exit")
    parser.add_argument("--preflight-timeout", type=float, default=15.0,
                        help="timeout in seconds per preflight probe (default: 15.0)")
    parser.add_argument("--timeout", type=float, default=600.0,
                        help="default timeout in seconds per subprocess command (default: 600.0)")
    args = parser.parse_args(raw)
    if subcommand_mode is not None:
        args.mode = subcommand_mode
    if not math.isfinite(args.timeout) or args.timeout <= 0:
        parser.error("--timeout must be positive")
    if not args.check_adapters and args.out is None:
        parser.error("the following arguments are required: --out")
    if not args.check_adapters and args.mode == "campaign" and not 3 <= args.repeat <= 20:
        parser.error("repeat must be between 3 and 20")
    return args


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    config = json.loads(args.config.read_text())
    if args.check_adapters:
        out = args.out.resolve() if args.out is not None else None
        return check_adapters_mode(args, config, out)
    out = args.out.resolve()
    out.mkdir(parents=True, exist_ok=False)
    recorder = Recorder(out, default_timeout=args.timeout)
    save(out / "config.json", config)
    if args.mode == "accuracy":
        return accuracy_mode(args, config, out, recorder)
    if args.mode == "latency":
        return latency_mode(args, config, out, recorder)
    if args.mode == "edit-latency":
        return edit_latency(args, config, out, recorder)
    configured_tools = [tool for tool in TOOLS if config.get(tool)]
    if not configured_tools:
        raise BenchError(f"campaign mode requires at least one configured tool ({', '.join(TOOLS)})")
    identities = {tool: binary_identity(config[tool]) for tool in configured_tools}
    save(out / "binaries.json", identities)
    checks: list[dict] = []
    store_sizes: dict[str, dict[str, int]] = {}
    corpus_manifests: dict[str, list[dict]] = {}
    cbm_persistence = _resolve_cbm_persistence(args, config)
    for repo in config["repositories"]:
        name = repo["name"]
        if not re.fullmatch(r"[a-z0-9_-]{1,40}", name):
            raise BenchError("repository name must be a safe directory component")
        for tool in configured_tools:
            prefix = f"{name}-{tool}"
            state = out / prefix
            state.mkdir()
            root = state / "repo"
            run(["git", "clone", "--quiet", "--no-hardlinks", "--no-checkout", repo["path"], str(root)], cwd=out)
            run(["git", "-c", "core.hooksPath=/dev/null", "checkout", "--quiet", "--detach", repo["revision"]], cwd=root)
            actual_revision = run(["git", "rev-parse", "HEAD"], cwd=root).stdout.strip()
            resolved_revision = run(["git", "rev-parse", repo["revision"] + "^{commit}"], cwd=Path(repo["path"])).stdout.strip()
            if actual_revision != resolved_revision:
                raise BenchError("clone revision differs from resolved source commit")
            save(state / "revision.json", {"actual": actual_revision, "source": resolved_revision})
            baseline = manifest(root)
            if name in corpus_manifests and baseline != corpus_manifests[name]:
                raise BenchError(f"corpus bytes differ across tool clones: {name}")
            corpus_manifests[name] = baseline
            save(state / "source-manifest.json", baseline)
            with source_guard(root, baseline, state), run_at_exit() as cleanup:
                fixtures = root / "audit_cases"
                fixtures.mkdir()
                for path, content in fixture_sources().items():
                    (fixtures / path).write_text(content)
                run(["git", "add", "--", "audit_cases"], cwd=root)
                save(state / "fixture-manifest.json", manifest(root))
                env = bench_env(state, tool)
                adapter = Adapter(tool, config[tool], root, state, prefix, cbm_persistence=cbm_persistence)
                if tool == "devmap":
                    paths = recorder.command(prefix + "-paths", [adapter.binary, "--json", "paths", str(root)], root, env)
                    locations = recorder.read(paths)
                    if locations["root"] != str(root):
                        raise BenchError("DevMap resolved a different repository")
                    adapter.db = Path(locations["db_path"])
                started = adapter.start(recorder, env, prefix)
                cleanup.append(lambda a=adapter, e=env, p=prefix: a.stop(recorder, e, p))
                if not started:
                    checks.append({"cell": prefix, "status": "index_failed"})
                    continue
                cold = recorder.command(prefix + "-cold", adapter.build(True), root, env)
                if not cold["ok"]:
                    checks.append({"cell": prefix, "status": "index_failed"})
                    continue
                if tool == "cbm" and cbm_persistence:
                    cbm_store = measure_cbm_store_bytes(root, state)
                    save(state / "cbm-store-size.json", cbm_store)
                    cold["store_size_bytes"] = cbm_store["total_bytes"]
                    cold["store_size_detail"] = cbm_store
                    store_sizes[prefix] = cbm_store
                for iteration in range(args.repeat):
                    recorder.command(prefix + "-warm", adapter.build(), root, env)
                for langfile in fixture_sources():
                    language = Path(langfile).stem
                    query = f"audit_{language}_leaf"
                    expected = ("audit_cases/" + langfile, query)
                    sample, checked = measure_search(recorder, adapter, prefix + "-cli-search-" + language, env, query, {expected})
                    checks.append({"cell": prefix + "-cli-" + language, **checked})
                # Repeat matched search requests separately from the language sample.
                for _ in range(args.repeat):
                    sample, checked = measure_search(recorder, adapter, prefix + "-cli-search-python-repeat", env,
                                                     "audit_python_leaf", {("audit_cases/python.py", "audit_python_leaf")})
                    checks.append({"cell": prefix + "-cli-repeat", **checked})
                server_argv = adapter.server()
                if server_argv is not None:
                    session = MCP(server_argv, root, env, state / "mcp.stderr")
                    started = session.started
                    try:
                        startup = session.initialize()
                        save(state / "mcp-schema.json", startup)
                        recorder.record({"label": prefix + "-mcp-startup", "ok": True,
                                         "wall_ms": (time.perf_counter() - started) * 1000})
                        queries = ["audit_" + Path(f).stem + "_leaf" for f in fixture_sources()] + ["audit_python_leaf"] * args.repeat
                        for query_index, query in enumerate(queries):
                            before = time.perf_counter()
                            call_spec = adapter.search_call(query)
                            if call_spec is None:
                                raise BenchError(f"no MCP search interface for {tool}")
                            native = session.call(*call_spec)
                            elapsed = (time.perf_counter() - before) * 1000
                            raw = f"{len(recorder.records):05}-{prefix}-mcp-search.json"
                            save(out / raw, native)
                            label = prefix + "-mcp-search-" + query
                            if query_index >= len(fixture_sources()):
                                label += "-repeat"
                            sample = {"label": label, "ok": True,
                                             "wall_ms": elapsed, "native": raw,
                                             "output_bytes": (out / raw).stat().st_size}
                            expected_file = next("audit_cases/" + f for f in fixture_sources()
                                                 if query == "audit_" + Path(f).stem + "_leaf")
                            checked = qualify_search(sample, tool, native, {(expected_file, query)})
                            recorder.record(sample)
                            checks.append({"cell": prefix + "-mcp-" + query, **checked})
                    except (BenchError, ValueError, OSError, KeyError) as exc:
                        recorder.record({"label": prefix + "-mcp-failed", "ok": False,
                                         "wall_ms": (time.perf_counter() - started) * 1000,
                                         "error": str(exc), "semantic_status": "unverified"})
                        checks.append({"cell": prefix + "-mcp", "status": "unverified", "error": str(exc)})
                    finally:
                        session.close()
                # Success requires observing changed content, moved definitions and
                # removal through the normal refresh path, not merely zero exit codes.
                probe = fixtures / "python.py"
                original = probe.read_bytes()
                for scenario in ("edit", "rename", "delete", "restore"):
                    for iteration in range(args.repeat):
                        moved = fixtures / "renamed.py"
                        probe.write_bytes(original)
                        if moved.exists():
                            moved.unlink()
                        reset = recorder.command(prefix + "-reset", adapter.build(), root, env)
                        _, initial = measure_search(recorder, adapter, prefix + "-check-reset", env,
                                                     "audit_python_leaf", {("audit_cases/python.py", "audit_python_leaf")})
                        setup_ok = reset["ok"] and initial.get("passed") is True
                        expected_path = "audit_cases/python.py"
                        query = "audit_python_leaf"
                        if scenario == "edit":
                            query = "audit_python_edit_" + str(iteration)
                            probe.write_bytes(original + f"\ndef {query}():\n    return audit_python_leaf()\n".encode())
                        elif scenario == "rename":
                            probe.rename(moved)
                            expected_path = "audit_cases/renamed.py"
                        elif scenario == "delete":
                            probe.unlink()
                        else:
                            probe.write_bytes(b"")
                            empty = recorder.command(prefix + "-empty", adapter.build(), root, env)
                            _, absent = measure_search(recorder, adapter, prefix + "-check-empty", env, query, set(),
                                                       path_prefix="audit_cases")
                            setup_ok = setup_ok and empty["ok"] and absent.get("passed") is True
                            probe.write_bytes(original)
                        update = recorder.command(prefix + "-" + scenario, adapter.build(), root, env)
                        path_prefix = "audit_cases" if scenario == "delete" else None
                        sample = recorder.command(
                            prefix + "-check-" + scenario,
                            adapter.search(query, path_prefix=path_prefix),
                            root,
                            env,
                        )
                        try:
                            expected = set() if scenario == "delete" else {(expected_path, query)}
                            checked = qualify_search(sample, tool, recorder.read_output(sample, tool), expected)
                            update["semantic_status"] = sample["semantic_status"]
                            checked["setup_verified"] = setup_ok
                            if not setup_ok or not update["ok"]:
                                checked["passed"] = False
                                checked["status"] = "setup_failed" if not setup_ok else "update_failed"
                                update["semantic_status"] = sample["semantic_status"] = "unverified"
                            checks.append({"cell": prefix + "-" + scenario, "iteration": iteration, **checked})
                        except (BenchError, ValueError, KeyError, TypeError) as exc:
                            update["semantic_status"] = sample["semantic_status"] = "unverified"
                            checks.append({"cell": prefix + "-" + scenario, "status": "unverified", "error": str(exc)})
                probe.write_bytes(original)
                recorder.command(prefix + "-final-restore", adapter.build(), root, env)
                mismatches = [row["path"] for row in baseline
                              if hashlib.sha256((root / row["path"]).read_bytes()).hexdigest() != row["sha256"]]
                checks.append({"cell": prefix + "-source-preservation", "checked": len(baseline), "mismatches": mismatches})
                save(out / "checks.json", checks)
                recorder.checkpoint()
                print(prefix + " complete", flush=True)
    groups: dict[str, list[float]] = {}
    for record in recorder.records:
        if record["ok"] and record.get("semantic_status", "passed") == "passed":
            groups.setdefault(record["label"], []).append(record["wall_ms"])
    save(out / "summary.json", {label: {"n": len(values), "median_ms": statistics.median(values),
                                      "min_ms": min(values), "max_ms": max(values)}
                               for label, values in groups.items()})
    save(out / "checks.json", checks)
    final_identities = {tool: binary_identity(config[tool]) for tool in configured_tools}
    save(out / "binaries-after.json", final_identities)
    changed = [tool for tool in configured_tools if identities[tool]["sha256"] != final_identities[tool]["sha256"]]
    if store_sizes:
        save(out / "store-sizes.json", store_sizes)
    save(out / "coverage.json", {"repositories": len(config["repositories"]), "tools": list(configured_tools),
        "languages": len(fixture_sources()), "samples": len(recorder.records),
        "failed_invocations": sum(not r["ok"] for r in recorder.records),
        "invalid_or_incomplete_answers": sum(r.get("semantic_status") in ("incorrect", "incomplete", "unverified") for r in recorder.records),
        "binary_changes": changed, "provenance_valid": not changed,
        "source_preservation_valid": True,
        "cbm_persistence": cbm_persistence,
        "store_sizes": store_sizes,
        "limitations": ["One cold sample per corpus/tool; do not rank cold medians.",
            "Native payloads differ; projected definitions are the comparison contract.",
            "Synthetic direct-function cases do not estimate repository-wide recall.",
            "No hosted credentials passed; bundled local extraction providers still differ.",
            "No population-wide or universally complete-coverage claim."]})
    if changed:
        raise BenchError(f"executable changed during campaign: {changed}; timings invalid")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
