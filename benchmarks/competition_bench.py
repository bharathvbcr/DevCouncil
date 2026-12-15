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
import hashlib
import json
import os
from pathlib import Path
import re
import selectors
import signal
import statistics
import subprocess
import threading
import time

from map_bench import BenchError, binary_identity, run
import ground_truth

MAX_RESPONSE = 16 * 1024 * 1024
MAX_SESSION_OUTPUT = 64 * 1024 * 1024
TOOLS = ("devmap", "codegraph", "cbm", "aider", "semgrep", "serena", "scip")
# Interleaved/edit-latency arms: config key -> tool kind. `devmap_b` is a second
# DevMap executable timed against the first in the same interleaved schedule.
ARMS = (
    ("devmap", "devmap"),
    ("devmap_b", "devmap"),
    ("codegraph", "codegraph"),
    ("cbm", "cbm"),
    ("aider", "aider"),
    ("semgrep", "semgrep"),
    ("serena", "serena"),
    ("scip", "scip"),
)
EDIT_LATENCY_REPEAT = (2, 60)
CALLERS_LIMIT = 1000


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


class Recorder:
    def __init__(self, out: Path):
        self.out = out
        self.records: list[dict] = []

    def command(self, label: str, argv: list[str], cwd: Path, env: dict,
                timeout: float = 180) -> dict:
        stem = f"{len(self.records):05}-{label}"
        begin = time.perf_counter()
        with (self.out / f"{stem}.stdout").open("wb") as stdout, (
            self.out / f"{stem}.stderr"
        ).open("wb") as stderr:
            process = subprocess.Popen(argv, cwd=cwd, env=env, stdout=stdout,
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
            deadline = time.monotonic() + timeout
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


def unwrap(value: object) -> object:
    if isinstance(value, dict) and "structuredContent" in value:
        return value["structuredContent"]
    if isinstance(value, dict) and "content" in value:
        texts = [x["text"] for x in value["content"] if x.get("type") == "text"]
        if len(texts) == 1:
            try:
                return json.loads(texts[0])
            except json.JSONDecodeError:
                return {"native_text": texts[0]}
    return value


def search_projection(tool: str, value: object) -> tuple[set[tuple[str, str]], bool]:
    """Definition-only projection. Missing/unknown schemas fail, never imply absence."""
    value = unwrap(value)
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
    if tool == "aider" and isinstance(value, dict) and isinstance(value.get("definitions"), list):
        truncated = value.get("truncated")
        if type(truncated) is not bool:
            raise BenchError("Aider search response missing boolean truncated flag")
        rows = set()
        for entry in value["definitions"]:
            if not isinstance(entry, dict) or not isinstance(entry.get("file"), str) or not isinstance(entry.get("symbol"), str):
                raise BenchError("malformed Aider search definition entry")
            rows.add((entry["file"], entry["symbol"]))
        return rows, truncated
    if tool == "semgrep" and isinstance(value, dict) and isinstance(value.get("results"), list):
        errors = value.get("errors")
        if not isinstance(errors, list):
            raise BenchError("Semgrep search response missing errors list")
        if errors:
            raise BenchError(f"Semgrep reported scan errors: {errors[0]}")
        rows = set()
        for entry in value["results"]:
            if not isinstance(entry, dict) or not isinstance(entry.get("path"), str) or not isinstance(entry.get("extra"), dict):
                raise BenchError("malformed Semgrep search result entry")
            symbol = entry["extra"].get("symbol")
            if not isinstance(symbol, str) or not symbol:
                raise BenchError("Semgrep search result missing extra.symbol")
            rows.add((entry["path"], symbol))
        incomplete = bool(value.get("truncated") or value.get("skipped_rules"))
        return rows, incomplete
    if tool == "serena":
        if isinstance(value, list):
            items, truncated = value, False
        elif isinstance(value, dict) and isinstance(value.get("symbols"), list):
            if "truncated" in value and type(value["truncated"]) is not bool:
                raise BenchError("Serena search response has non-boolean truncated flag")
            items, truncated = value["symbols"], bool(value.get("truncated", False))
        else:
            raise BenchError("unrecognized serena search response; native output retained")
        rows = set()
        for entry in items:
            if (not isinstance(entry, dict) or not isinstance(entry.get("relative_path"), str)
                    or not isinstance(entry.get("name_path"), str)):
                raise BenchError("malformed Serena search symbol entry")
            rows.add((entry["relative_path"], entry["name_path"].rsplit("/", 1)[-1]))
        return rows, truncated
    if tool == "scip" and isinstance(value, dict):
        if isinstance(value.get("items"), list):
            truncated = value.get("truncated")
            if type(truncated) is not bool:
                raise BenchError("SCIP search response missing boolean truncated flag")
            rows = set()
            for entry in value["items"]:
                if not isinstance(entry, dict) or not isinstance(entry.get("file"), str) or not isinstance(entry.get("symbol"), str):
                    raise BenchError("malformed SCIP search item")
                rows.add((entry["file"], entry["symbol"]))
            return rows, truncated
        if isinstance(value.get("documents"), list):
            if "truncated" in value and type(value["truncated"]) is not bool:
                raise BenchError("SCIP search response has non-boolean truncated flag")
            rows = set()
            for doc in value["documents"]:
                if not isinstance(doc, dict) or not isinstance(doc.get("relative_path"), str) or not isinstance(doc.get("symbols"), list):
                    raise BenchError("malformed SCIP document entry")
                for sym in doc["symbols"]:
                    if not isinstance(sym, dict) or not isinstance(sym.get("display_name"), str):
                        raise BenchError("malformed SCIP symbol entry")
                    rows.add((doc["relative_path"], sym["display_name"]))
            return rows, bool(value.get("truncated", False))
    raise BenchError(f"unrecognized {tool} search response; native output retained")


def manifest(root: Path) -> list[dict]:
    paths = subprocess.check_output(["git", "ls-files", "-z"], cwd=root).split(b"\0")
    return [{"path": os.fsdecode(path), "bytes": (root / os.fsdecode(path)).stat().st_size,
             "sha256": hashlib.sha256((root / os.fsdecode(path)).read_bytes()).hexdigest()}
            for path in paths if path and (root / os.fsdecode(path)).is_file()
            and not (root / os.fsdecode(path)).is_symlink()]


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


def qualify_search(record: dict, tool: str, native: object, expected: set[tuple[str, str]]) -> dict:
    try:
        rows, incomplete = search_projection(tool, native)
        normalized = {(path, name.rsplit(".", 1)[-1]) for path, name in rows}
        status = "incomplete" if incomplete else "passed" if normalized == expected else "incorrect"
        record["semantic_status"] = status
        return {"expected": sorted(expected), "returned": sorted(normalized),
                "incomplete": incomplete, "passed": status == "passed"}
    except (BenchError, ValueError, KeyError, TypeError, IndexError) as exc:
        record["semantic_status"] = "unverified"
        return {"status": "unverified", "error": str(exc)}


class Adapter:
    def __init__(self, tool: str, binary: str, root: Path, state: Path, project: str):
        self.tool, self.binary, self.root, self.state, self.project = tool, binary, root, state, project
        self.db = state / "devmap.sqlite"
        self.scip_index = state / "index.scip"

    def build(self, cold: bool = False) -> list[str] | None:
        if self.tool == "devmap":
            return [self.binary, "--db", str(self.db), "--json", "--progress", "never", "build", str(self.root)]
        if self.tool == "codegraph":
            return [self.binary, "init" if cold else "sync", str(self.root), *(["--yes"] if cold else [])]
        if self.tool == "cbm":
            return [self.binary, "cli", "index_repository", "--repo-path", str(self.root), "--name", self.project,
                    "--mode", "full", "--persistence", "false"]
        if self.tool == "aider":
            return [self.binary, "--show-repo-map", "--no-auto-commits", "--no-git", "--yes", "--exit"]
        if self.tool == "scip":
            return [self.binary, "index", "--output", str(self.scip_index)]
        # semgrep (indexless scan) and serena (on-demand LSP via MCP) have no standalone index build.
        return None

    def search(self, query: str) -> list[str] | None:
        if self.tool == "devmap":
            return [self.binary, "--db", str(self.db), "--json", "search", query, "--budget", "10000"]
        if self.tool == "codegraph":
            return [self.binary, "query", query, "--path", str(self.root), "--limit", "100", "--json"]
        if self.tool == "cbm":
            return [self.binary, "cli", "search_graph", "--project", self.project,
                    "--name-pattern", "^" + re.escape(query) + "$", "--format", "json", "--limit", "100"]
        if self.tool == "aider":
            return [self.binary, "--show-repo-map", "--no-auto-commits", "--no-git", "--yes", "--exit",
                    "--json", "--query", query]
        if self.tool == "semgrep":
            return [self.binary, "scan", "--json", "--no-git-ignore", "--metrics=off",
                    "--pattern", query, str(self.root)]
        if self.tool == "scip":
            return [self.binary, "snapshot", "--from", str(self.scip_index), "--json", "--symbol", query]
        return None

    def callers(self, symbol: str) -> list[str] | None:
        """Direct callers of `symbol`, or None where this harness has not
        verified a callers interface for the tool."""
        if self.tool == "devmap":
            return [self.binary, "--db", str(self.db), "--json", "impact", symbol,
                    "--depth", "1", "--budget", "100000"]
        if self.tool == "codegraph":
            return [self.binary, "callers", symbol, "--path", str(self.root),
                    "--limit", str(CALLERS_LIMIT), "--json"]
        if self.tool == "semgrep":
            return [self.binary, "scan", "--json", "--no-git-ignore", "--metrics=off",
                    "--pattern", f"{symbol}(...)", str(self.root)]
        if self.tool == "scip":
            return [self.binary, "references", "--from", str(self.scip_index), "--json", symbol]
        return None

    def references(self, symbol: str, target_file: str | None = None,
                   qualified_symbol: str | None = None) -> list[str] | None:
        """Namesake-disambiguated references/callers CLI command, or None if unsupported."""
        target = qualified_symbol or (f"{target_file}::{symbol}" if target_file and "::" not in symbol else symbol)
        if self.tool == "devmap":
            return [self.binary, "--db", str(self.db), "--json", "impact", target,
                    "--depth", "1", "--budget", "100000"]
        if self.tool == "codegraph":
            return self.callers(symbol)
        if self.tool == "semgrep":
            return self.callers(symbol)
        if self.tool == "scip":
            return [self.binary, "references", "--from", str(self.scip_index), "--json", target]
        return None

    def impact(self, target: str, depth: int = 3) -> list[str] | None:
        """Multi-hop transitive inbound impact CLI command, or None if unsupported."""
        if self.tool == "devmap":
            return [self.binary, "--db", str(self.db), "--json", "impact", target,
                    "--depth", str(depth), "--budget", "100000"]
        return None

    def affected_tests(self, targets: list[str], depth: int = 3) -> list[str] | None:
        """Affected tests CLI command, or None if unsupported."""
        if self.tool == "devmap":
            return [self.binary, "--db", str(self.db), "--json", "affected-tests", *targets,
                    "--depth", str(depth), "--budget", "100000"]
        return None

    def server(self) -> list[str] | None:
        if self.tool == "devmap":
            return [self.binary, "--db", str(self.db), "mcp", "--root", str(self.root)]
        if self.tool == "codegraph":
            return [self.binary, "serve", "--mcp", "--path", str(self.root), "--no-watch"]
        if self.tool == "cbm":
            return [self.binary]
        if self.tool == "serena":
            return [self.binary, "start-mcp-server", "--project", str(self.root)]
        return None

    def search_call(self, query: str) -> tuple[str, dict] | None:
        if self.tool == "devmap":
            return "devmap_search", {"query": query, "repo_path": str(self.root), "budget": 10000}
        if self.tool == "codegraph":
            return "codegraph_search", {"query": query, "projectPath": str(self.root), "limit": 100}
        if self.tool == "cbm":
            return "search_graph", {"project": self.project, "name_pattern": "^" + re.escape(query) + "$", "format": "json", "limit": 100}
        if self.tool == "serena":
            return "find_symbol", {"name_path_pattern": query}
        return None

    def references_call(self, symbol: str, target_file: str | None = None,
                        qualified_symbol: str | None = None) -> tuple[str, dict] | None:
        target = qualified_symbol or (f"{target_file}::{symbol}" if target_file and "::" not in symbol else symbol)
        if self.tool == "devmap":
            return "devmap_impact", {"target": target, "depth": 1, "budget": 100000}
        if self.tool == "serena":
            params: dict[str, object] = {"name_path": symbol}
            if target_file:
                params["relative_path"] = target_file
            return "find_referencing_symbols", params
        return None

    def impact_call(self, target: str, depth: int = 3) -> tuple[str, dict] | None:
        if self.tool == "devmap":
            return "devmap_impact", {"target": target, "depth": depth, "budget": 100000}
        return None

    def affected_tests_call(self, targets: list[str], depth: int = 3) -> tuple[str, dict] | None:
        if self.tool == "devmap":
            return "devmap_affected_tests", {"targets": list(targets), "depth": depth, "budget": 100000}
        return None


def measure_search(recorder: Recorder, adapter: Adapter, label: str, env: dict,
                   query: str, expected: set[tuple[str, str]]) -> tuple[dict, dict]:
    sample = recorder.command(label, adapter.search(query), adapter.root, env)
    try:
        checked = qualify_search(sample, adapter.tool, recorder.read(sample), expected)
    except (BenchError, ValueError) as exc:
        sample["semantic_status"] = "unverified"
        checked = {"status": "unverified", "error": str(exc)}
    return sample, checked


def _bare_symbol(symbol: str) -> str:
    return symbol.rsplit("::", 1)[-1].rsplit(".", 1)[-1].rsplit("/", 1)[-1]


def callers_projection(tool: str, symbol: str, value: object) -> tuple[set[tuple[str, str]], bool, dict]:
    """Function-level direct callers as (file, name), whether the answer was
    capped, and what was set aside. Unknown schemas fail, never imply absence."""
    value = unwrap(value)
    if tool == "devmap" and isinstance(value, dict) and "items" in value:
        if value.get("resolution") != "Available":
            raise BenchError("DevMap impact resolution is not Available")
        rows, other = set(), 0
        for item in value["items"]:
            if item["edge_kind"] == "Calls" and item["target_symbol"].rsplit("::", 1)[-1].rsplit(".", 1)[-1] == symbol:
                rows.add((item["source_file"], item["source_symbol"].rsplit("::", 1)[-1].rsplit(".", 1)[-1]))
            else:
                other += 1
        namesakes = value.get("unresolved_namesakes") or {}
        return rows, bool(value["truncated"] or value.get("hidden") or value.get("walk_incomplete")), {
            "non_call_edges": other, "unresolved_namesake_sites": len(namesakes.get("sites") or [])}
    if tool == "codegraph" and isinstance(value, dict) and isinstance(value.get("callers"), list):
        callable_kinds = {"function", "method"}
        rows = {(row["filePath"], row["name"]) for row in value["callers"] if row["kind"] in callable_kinds}
        other = sum(row["kind"] not in callable_kinds for row in value["callers"])
        return rows, len(value["callers"]) >= CALLERS_LIMIT, {"non_function_rows": other}
    if tool == "semgrep" and isinstance(value, dict) and isinstance(value.get("results"), list):
        errors = value.get("errors")
        if not isinstance(errors, list):
            raise BenchError("Semgrep callers response missing errors list")
        if errors:
            raise BenchError(f"Semgrep reported scan errors: {errors[0]}")
        rows = set()
        for entry in value["results"]:
            if not isinstance(entry, dict) or not isinstance(entry.get("path"), str) or not isinstance(entry.get("extra"), dict):
                raise BenchError("malformed Semgrep callers result entry")
            caller_name = entry["extra"].get("enclosing_symbol") or entry["extra"].get("symbol")
            if not isinstance(caller_name, str) or not caller_name:
                raise BenchError("Semgrep callers result missing extra.enclosing_symbol/symbol")
            rows.add((entry["path"], _bare_symbol(caller_name)))
        incomplete = bool(value.get("truncated") or value.get("skipped_rules"))
        return rows, incomplete, {}
    if tool == "serena":
        if isinstance(value, list):
            items, truncated = value, False
        elif isinstance(value, dict) and isinstance(value.get("references"), list):
            if "truncated" in value and type(value["truncated"]) is not bool:
                raise BenchError("Serena references response has non-boolean truncated flag")
            items, truncated = value["references"], bool(value.get("truncated", False))
        else:
            raise BenchError("unrecognized serena callers response; native output retained")
        rows = set()
        for entry in items:
            if (not isinstance(entry, dict) or not isinstance(entry.get("relative_path"), str)
                    or not isinstance(entry.get("name_path"), str)):
                raise BenchError("malformed Serena reference entry")
            rows.add((entry["relative_path"], _bare_symbol(entry["name_path"])))
        return rows, truncated, {}
    if tool == "scip" and isinstance(value, dict) and isinstance(value.get("references"), list):
        truncated = value.get("truncated")
        if type(truncated) is not bool:
            raise BenchError("SCIP references response missing boolean truncated flag")
        rows = set()
        for entry in value["references"]:
            if not isinstance(entry, dict) or not isinstance(entry.get("file"), str) or not isinstance(entry.get("symbol"), str):
                raise BenchError("malformed SCIP reference entry")
            rows.add((entry["file"], _bare_symbol(entry["symbol"])))
        return rows, truncated, {}
    raise BenchError(f"unrecognized {tool} callers response; native output retained")


def references_projection(tool: str, symbol: str, target_file: str | None,
                          value: object) -> tuple[set[tuple[str, str]], bool, dict]:
    """Project namesake-disambiguated references to (file, symbol) pairs.
    Every returned call/reference edge is counted so namesake conflation reduces precision."""
    value = unwrap(value)
    if tool == "devmap" and isinstance(value, dict) and "items" in value:
        if value.get("resolution") != "Available":
            raise BenchError("DevMap references resolution is not Available")
        if not isinstance(value["items"], list):
            raise BenchError("DevMap references items must be a list")
        if type(value.get("truncated")) is not bool:
            raise BenchError("DevMap references missing boolean truncated flag")
        rows, other = set(), 0
        for item in value["items"]:
            if not isinstance(item, dict) or not isinstance(item.get("source_file"), str) or not isinstance(item.get("source_symbol"), str):
                raise BenchError("malformed DevMap references edge")
            if item.get("edge_kind") in ("Calls", "References"):
                rows.add((item["source_file"], _bare_symbol(item["source_symbol"])))
            else:
                other += 1
        namesakes = value.get("unresolved_namesakes") or {}
        incomplete = bool(value["truncated"] or value.get("hidden") or value.get("walk_incomplete"))
        return rows, incomplete, {
            "non_reference_edges": other,
            "unresolved_namesake_sites": len(namesakes.get("sites") or []),
            "target_file": target_file,
        }
    return callers_projection(tool, symbol, value)


def impact_projection(tool: str, target: str, value: object) -> tuple[set[tuple[str, str]], bool, dict]:
    """Project multi-hop transitive inbound impact to (file, symbol) pairs."""
    value = unwrap(value)
    if tool == "devmap" and isinstance(value, dict):
        if "items" in value:
            if value.get("resolution") != "Available":
                raise BenchError("DevMap impact resolution is not Available")
            if not isinstance(value["items"], list):
                raise BenchError("DevMap impact items must be a list")
            if type(value.get("truncated")) is not bool:
                raise BenchError("DevMap impact missing boolean truncated flag")
            rows, other = set(), 0
            for item in value["items"]:
                if not isinstance(item, dict) or not isinstance(item.get("source_file"), str) or not isinstance(item.get("source_symbol"), str):
                    raise BenchError("malformed DevMap impact edge")
                if item.get("edge_kind") in ("Calls", "References"):
                    rows.add((item["source_file"], _bare_symbol(item["source_symbol"])))
                else:
                    other += 1
            incomplete = bool(value["truncated"] or value.get("hidden") or value.get("walk_incomplete"))
            return rows, incomplete, {"non_call_edges": other}
        if isinstance(value.get("layers"), dict) and isinstance(value["layers"].get("items"), list):
            layers = value["layers"]
            if layers.get("resolution") != "Available":
                raise BenchError("DevMap layered impact resolution is not Available")
            rows = set()
            for layer in layers["items"]:
                if not isinstance(layer, dict) or not isinstance(layer.get("nodes"), list):
                    raise BenchError("malformed DevMap impact layer")
                for node in layer["nodes"]:
                    if not isinstance(node, str) or "::" not in node:
                        raise BenchError(f"malformed DevMap layer node: {node!r}")
                    file_path, sym = node.split("::", 1)
                    rows.add((file_path, _bare_symbol(sym)))
            incomplete = bool(layers.get("truncated") or layers.get("hidden") or layers.get("walk_incomplete"))
            return rows, incomplete, {"layered": True}
    raise BenchError(f"unrecognized {tool} impact response; native output retained")


def affected_tests_projection(tool: str, value: object) -> tuple[set[str], bool, dict]:
    """Project affected-tests responses to a set of test file paths."""
    value = unwrap(value)
    if tool == "devmap" and isinstance(value, dict) and isinstance(value.get("tests"), dict):
        tests = value["tests"]
        if tests.get("resolution") != "Available":
            raise BenchError("DevMap affected-tests resolution is not Available")
        items = tests.get("items")
        if not isinstance(items, list):
            raise BenchError("DevMap affected-tests items must be a list")
        total, shown, hidden = tests.get("total"), tests.get("shown"), tests.get("hidden")
        if any(type(n) is not int or n < 0 for n in (total, shown, hidden)) or shown != len(items):
            raise BenchError("inconsistent DevMap affected-tests counts")
        if type(tests.get("truncated")) is not bool:
            raise BenchError("DevMap affected-tests missing boolean truncated flag")
        paths = set()
        for item in items:
            if not isinstance(item, dict) or not isinstance(item.get("path"), str) or not item["path"]:
                raise BenchError("malformed DevMap affected-tests item")
            paths.add(item["path"])
        incomplete = bool(tests["truncated"] or hidden or total != shown or tests.get("walk_incomplete"))
        return paths, incomplete, {"total": total, "shown": shown, "hidden": hidden}
    raise BenchError(f"unrecognized {tool} affected-tests response; native output retained")


def caller_check(recorder: Recorder, adapter: Adapter, arm: str, env: dict, truth: dict) -> dict:
    """Score one arm's callers answers against the generated truth."""
    if adapter.callers("probe") is None:
        return {"arm": arm, "status": "not_measured",
                "reason": f"no callers interface verified for {adapter.tool} in this harness"}
    per_symbol, totals = [], {"expected": 0, "returned": 0, "true_positives": 0}
    capped = unverified = 0
    for symbol, rows in truth["callers"].items():
        expected = {tuple(row) for row in rows}
        sample = recorder.command(f"{arm}-callers-{symbol}", adapter.callers(symbol), adapter.root, env)
        try:
            returned, incomplete, set_aside = callers_projection(adapter.tool, symbol, recorder.read(sample))
        except (BenchError, ValueError, KeyError, TypeError) as exc:
            unverified += 1
            per_symbol.append({"symbol": symbol, "status": "unverified", "error": str(exc),
                               "native": sample["stdout"]})
            continue
        scored = ground_truth.score(expected, returned)
        capped += incomplete
        per_symbol.append({"symbol": symbol, "incomplete": incomplete, "native": sample["stdout"],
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


def summarize_latency(samples: list[dict]) -> dict:
    """Per arm and scenario: n, min, median, max over verified samples only,
    the failures beside them, and the same split by position in the round."""
    summary: dict[str, dict] = {}
    for sample in samples:
        cell = summary.setdefault(f"{sample['arm']}/{sample['scenario']}",
                                  {"verified_ms": [], "failed": 0, "by_position": {}})
        if not sample["verified"]:
            cell["failed"] += 1
            continue
        cell["verified_ms"].append(sample["wall_ms"])
        cell["by_position"].setdefault(str(sample["position"]), []).append(sample["wall_ms"])

    def stats(values: list[float]) -> dict:
        if not values:
            return {"n": 0, "min_ms": None, "median_ms": None, "max_ms": None, "rel_spread": None}
        low = min(values)
        high = max(values)
        return {"n": len(values), "min_ms": low, "median_ms": statistics.median(values),
                "max_ms": high, "rel_spread": (high - low) / low if low > 0 else 0.0}

    return {key: {**stats(cell["verified_ms"]), "failed": cell["failed"],
                  "by_position": {position: stats(values) for position, values in sorted(cell["by_position"].items())}}
            for key, cell in sorted(summary.items())}


def bench_env(state: Path) -> dict:
    env = {key: value for key, value in os.environ.items() if key in (
        "PATH", "HOME", "TMPDIR", "LANG", "LC_ALL", "USER", "LOGNAME", "SystemRoot")}
    env.update({"XDG_CONFIG_HOME": str(state / "config"), "XDG_CACHE_HOME": str(state / "cache"),
                "XDG_DATA_HOME": str(state / "data"), "CBM_CACHE_DIR": str(state / "cbm"),
                "DO_NOT_TRACK": "1", "NO_COLOR": "1", "CODEGRAPH_MCP_TOOLS": "search,callers"})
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
    arms = [(key, tool) for key, tool in ARMS if config.get(key)]
    skipped = [key for key, _ in ARMS if not config.get(key)]
    names = [key for key, _ in arms]
    low, high = EDIT_LATENCY_REPEAT
    if not low <= args.repeat <= high:
        raise BenchError(f"edit-latency repeat must be between {low} and {high}")
    orders = counterbalanced_orders(names, args.repeat)
    identities = {key: binary_identity(config[key]) for key in names}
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
            env = bench_env(state)
            adapter = Adapter(tool, config[key], root, state, prefix)
            if tool == "devmap":
                paths = recorder.command(prefix + "-paths", [adapter.binary, "--json", "paths", str(root)], root, env)
                locations = recorder.read(paths)
                if locations["root"] != str(root):
                    raise BenchError("DevMap resolved a different repository")
                adapter.db = Path(locations["db_path"])
            cold = recorder.command(prefix + "-cold", adapter.build(True), root, env)
            if not cold["ok"]:
                cold_failed.append(key)
                continue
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
                    check = recorder.command(f"{name}-{arm}-check-{scenario}", adapter.search(symbol), adapter.root, env)
                    try:
                        checked = qualify_search(check, adapter.tool, recorder.read(check), expected)
                    except (BenchError, ValueError) as exc:
                        checked = {"passed": False, "error": str(exc)}
                    verified = bool(update["ok"] and checked.get("passed") is True)
                    update.update({"arm": arm, "tool": adapter.tool, "scenario": scenario, "round": round_index,
                                   "position": position, "loadavg": load, "verified": verified,
                                   "semantic_status": "passed" if verified else "unverified"})
                    samples.append({key: update[key] for key in ("arm", "scenario", "round", "position",
                                                                 "wall_ms", "verified", "loadavg", "measurement_id")})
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
    report["summary"] = summarize_latency(samples)
    save(out / "samples.json", samples)
    save(out / "edit-latency.json", report)
    final = {key: binary_identity(config[key]) for key in names}
    save(out / "binaries-after.json", final)
    changed = [key for key in names if identities[key]["sha256"] != final[key]["sha256"]]
    if changed:
        raise BenchError(f"executable changed during campaign: {changed}; timings invalid")
    if any(value != "unchanged" for repo in report["repositories"] for value in repo["source_verification"].values()):
        raise BenchError("a corpus changed during the edit-latency rounds; timings invalid")
    return 0


def _resolve_pack_path(pack_value: str, config_dir: Path | None) -> Path:
    path = Path(pack_value)
    if not path.is_absolute() and config_dir is not None:
        return (config_dir / path).resolve()
    return path.resolve()


def _summarize_capability(arm: str, capability: str, cases: list[dict],
                          unverified: int, capped: int) -> dict:
    verified_scores = [c for c in cases if c.get("status") != "unverified"]
    agg = ground_truth.aggregate_scores(verified_scores)
    return {
        "arm": arm,
        "capability": capability,
        "status": "measured" if not unverified else "partially_unverified",
        "cases": len(cases),
        "unverified_cases": unverified,
        "capped_answers": capped,
        **agg,
        "per_case": cases,
    }


def _evaluate_query_case(tool: str, capability: str, case: dict, native: object,
                         record: dict, raw_ref: str) -> tuple[dict, bool]:
    """Project and score one CLI or MCP query response against ground truth."""
    try:
        if capability == "references":
            returned, incomplete, aside = references_projection(
                tool, case["symbol"], case.get("target_file"), native
            )
            expected = {tuple(row) for row in case["expected"]}
            scored = ground_truth.score(expected, returned)
        elif capability == "transitive_impact":
            returned, incomplete, aside = impact_projection(tool, case["target"], native)
            expected = {tuple(row) for row in case["expected"]}
            scored = ground_truth.score(expected, returned)
        elif capability == "affected_tests":
            returned, incomplete, aside = affected_tests_projection(tool, native)
            expected = set(case["expected"])
            scored = ground_truth.score_paths(expected, returned)
        else:
            raise BenchError(f"unknown capability: {capability}")
    except (BenchError, ValueError, KeyError, TypeError, IndexError) as exc:
        record["semantic_status"] = "unverified"
        return {"id": case["id"], "status": "unverified", "error": str(exc), "native": raw_ref}, False

    exact = not incomplete and not scored["missed"] and not scored["extra"]
    has_signal = (scored["true_positives"] > 0) if scored["expected"] else (scored["returned"] == 0)
    verified = bool(record.get("ok") and not incomplete and has_signal)
    record["semantic_status"] = "incomplete" if incomplete else ("passed" if exact else "partial")
    entry = {"id": case["id"], "incomplete": incomplete, "exact_match": exact,
             "native": raw_ref, **aside, **scored}
    return entry, verified


def interleaved_eval(args: argparse.Namespace, config: dict, out: Path,
                     recorder: Recorder, config_dir: Path | None = None) -> int:
    """Unified counterbalanced interleaved benchmark across pinned repos and competitors.

    Runs cold index build, incremental edit/restore, CLI queries (references with
    namesake disambiguation, transitive impact, affected tests), and persistent
    MCP queries in counterbalanced rounds. Unconfigured arms are listed in
    `skipped_arms`; unsupported capabilities are explicitly marked `not_measured`.
    """
    arms = [(key, tool) for key, tool in ARMS if config.get(key)]
    skipped = [key for key, _ in ARMS if not config.get(key)]
    names = [key for key, _ in arms]
    low, high = EDIT_LATENCY_REPEAT
    if not low <= args.repeat <= high:
        raise BenchError(f"interleaved repeat must be between {low} and {high}")
    orders = counterbalanced_orders(names, args.repeat)
    identities = {key: binary_identity(config[key]) for key in names}
    save(out / "binaries.json", identities)

    samples: list[dict] = []
    report: dict = {
        "mode": "interleaved",
        "repeat": args.repeat,
        "seed": args.seed,
        "arms": names,
        "skipped_arms": skipped,
        "repositories": [],
    }

    for repo in config["repositories"]:
        name = repo["name"]
        if not re.fullmatch(r"[a-z0-9_-]{1,40}", name):
            raise BenchError("repository name must be a safe directory component")
        adapters: dict[str, Adapter] = {}
        envs: dict[str, dict] = {}
        baselines: dict[str, list[dict]] = {}
        cold_status: dict[str, dict] = {}
        cold_failed: list[str] = []
        repo_truth: dict | None = None
        is_pack = bool(repo.get("ground_truth_pack"))

        for key, tool in arms:
            prefix = f"{name}-{key}"
            state = out / prefix
            state.mkdir()
            root = state / "repo"
            clone_revision(out, repo, root, state)
            if is_pack:
                pack_path = _resolve_pack_path(repo["ground_truth_pack"], config_dir)
                try:
                    loaded = ground_truth.load_pack(pack_path, repo_root=root, expected_repo=name)
                except ground_truth.PackValidationError as exc:
                    raise BenchError(str(exc)) from exc
                if repo_truth is None:
                    repo_truth = loaded
            else:
                planted = ground_truth.generate(root, args.seed, include_namesakes=True)
                run(["git", "add", "--", *sorted({Path(p).parts[0] for p in ground_truth.sources(args.seed, include_namesakes=True)})], cwd=root)
                if repo_truth is None:
                    repo_truth = planted
            baselines[key] = manifest(root)
            save(state / "source-manifest.json", baselines[key])
            env = bench_env(state)
            adapter = Adapter(tool, config[key], root, state, prefix)
            if tool == "devmap":
                paths = recorder.command(prefix + "-paths", [adapter.binary, "--json", "paths", str(root)], root, env)
                locations = recorder.read(paths)
                if locations["root"] != str(root):
                    raise BenchError("DevMap resolved a different repository")
                adapter.db = Path(locations["db_path"])
            adapters[key], envs[key] = adapter, env

        if set(baselines) != set(names) or len({json.dumps(b) for b in baselines.values()}) != 1:
            raise BenchError(f"corpus bytes differ across arm clones: {name}")
        assert repo_truth is not None
        save(out / f"{name}-ground-truth.json", repo_truth)

        # Counterbalanced cold index build across arms (single round in first order).
        for position, key in enumerate(orders[0]):
            adapter, env = adapters[key], envs[key]
            build_cmd = adapter.build(True)
            if build_cmd is None:
                cold_status[key] = {"status": "not_measured", "reason": f"{adapter.tool} has no standalone index build"}
                continue
            cold = recorder.command(f"{name}-{key}-cold", build_cmd, adapter.root, env)
            cold.update({"arm": key, "tool": adapter.tool, "scenario": "cold-build", "round": 0,
                         "position": position, "loadavg": os.getloadavg(), "verified": bool(cold["ok"])})
            samples.append({k: cold[k] for k in ("arm", "scenario", "round", "position",
                                                 "wall_ms", "verified", "loadavg", "measurement_id")})
            if not cold["ok"]:
                cold_failed.append(key)
                cold_status[key] = {"status": "failed", "exit_code": cold["exit_code"]}
                adapters.pop(key, None)
                envs.pop(key, None)
            else:
                cold_status[key] = {"status": "measured", "wall_ms": cold["wall_ms"]}

        live_orders = [[arm for arm in order if arm in adapters] for order in orders]
        if cold_failed:
            report.setdefault("unbalanced", []).append({"repository": name, "cold_failed": cold_failed})

        edit_probe_rel = repo.get("edit_probe_file") if is_pack else ground_truth.module_path("python", 0)
        cli_scores: dict[str, dict[str, dict]] = {key: {} for key in adapters}
        mcp_scores: dict[str, dict[str, dict]] = {key: {} for key in adapters}
        edit_status: dict[str, dict] = {}
        mcp_startup_status: dict[str, dict] = {}

        def _run_cli_capability(arm: str, capability: str, cases: list[dict],
                                round_index: int, position: int) -> None:
            adapter, env = adapters[arm], envs[arm]
            probe_cmd = None
            if capability == "references":
                probe_cmd = adapter.references("probe", "probe.py")
            elif capability == "transitive_impact":
                probe_cmd = adapter.impact("probe", 2)
            elif capability == "affected_tests":
                probe_cmd = adapter.affected_tests(["probe"], 2)
            if probe_cmd is None:
                cli_scores[arm][capability] = {
                    "arm": arm, "capability": capability, "status": "not_measured",
                    "reason": f"no CLI {capability} interface verified for {adapter.tool} in this harness",
                }
                return
            case_rows: list[dict] = []
            unverified = capped = 0
            for case in cases:
                if capability == "references":
                    cmd = adapter.references(case["symbol"], case.get("target_file"), case.get("qualified_symbol"))
                elif capability == "transitive_impact":
                    cmd = adapter.impact(case["target"], case["depth"])
                else:
                    cmd = adapter.affected_tests(case["targets"], case["depth"])
                assert cmd is not None
                load = os.getloadavg()
                rec = recorder.command(f"{name}-{arm}-cli-{capability}-{case['id']}-r{round_index}", cmd, adapter.root, env)
                try:
                    native = recorder.read(rec)
                    row, verified = _evaluate_query_case(adapter.tool, capability, case, native, rec, rec["stdout"])
                except (BenchError, ValueError) as exc:
                    rec["semantic_status"] = "unverified"
                    row = {"id": case["id"], "status": "unverified", "error": str(exc), "native": rec["stdout"]}
                    verified = False
                if row.get("status") == "unverified":
                    unverified += 1
                elif row.get("incomplete"):
                    capped += 1
                case_rows.append(row)
                rec.update({"arm": arm, "tool": adapter.tool, "scenario": f"cli-{capability}",
                            "round": round_index, "position": position, "loadavg": load, "verified": verified})
                samples.append({k: rec[k] for k in ("arm", "scenario", "round", "position",
                                                    "wall_ms", "verified", "loadavg", "measurement_id")})
            if round_index == 0:
                cli_scores[arm][capability] = _summarize_capability(arm, capability, case_rows, unverified, capped)

        def cli_and_edit_step(arm: str, round_index: int, position: int) -> None:
            adapter, env = adapters[arm], envs[arm]
            # 1. Incremental edit + restore when probe file & build/search are supported.
            if edit_probe_rel and adapter.build() is not None and adapter.search("probe") is not None:
                probe = adapter.root / edit_probe_rel
                original = probe.read_bytes()
                symbol = f"gt_interleaved_edit_r{round_index}"
                load = os.getloadavg()
                try:
                    probe.write_bytes(original + f"\n\ndef {symbol}():\n    return 1\n".encode())
                    for scenario, expected in (("edit", {(edit_probe_rel, symbol)}), ("restore", set())):
                        if scenario == "restore":
                            probe.write_bytes(original)
                        build_cmd = adapter.build()
                        search_cmd = adapter.search(symbol)
                        assert build_cmd is not None and search_cmd is not None
                        update = recorder.command(f"{name}-{arm}-{scenario}-r{round_index}", build_cmd, adapter.root, env)
                        check = recorder.command(f"{name}-{arm}-check-{scenario}-r{round_index}", search_cmd, adapter.root, env)
                        try:
                            checked = qualify_search(check, adapter.tool, recorder.read(check), expected)
                        except (BenchError, ValueError) as exc:
                            checked = {"passed": False, "error": str(exc)}
                        verified = bool(update["ok"] and checked.get("passed") is True)
                        update.update({"arm": arm, "tool": adapter.tool, "scenario": scenario, "round": round_index,
                                       "position": position, "loadavg": load, "verified": verified,
                                       "semantic_status": "passed" if verified else "unverified"})
                        samples.append({k: update[k] for k in ("arm", "scenario", "round", "position",
                                                               "wall_ms", "verified", "loadavg", "measurement_id")})
                finally:
                    probe.write_bytes(original)
                edit_status[arm] = {"status": "measured", "probe_file": edit_probe_rel}
            elif arm not in edit_status:
                reason = ("no edit_probe_file configured for pinned repository" if not edit_probe_rel
                          else f"{adapter.tool} lacks incremental build/search CLI")
                edit_status[arm] = {"status": "not_measured", "reason": reason}

            # 2. CLI ground-truth queries.
            for capability in ("references", "transitive_impact", "affected_tests"):
                _run_cli_capability(arm, capability, repo_truth.get(capability, []), round_index, position)

        # Open persistent MCP sessions for all MCP-capable active arms.
        mcp_sessions: dict[str, MCP] = {}
        for key, adapter in adapters.items():
            server_cmd = adapter.server()
            if server_cmd is None:
                mcp_startup_status[key] = {"status": "not_measured", "reason": f"{adapter.tool} has no local MCP server"}
                for capability in ("references", "transitive_impact", "affected_tests"):
                    mcp_scores[key][capability] = {
                        "arm": key, "capability": capability, "status": "not_measured",
                        "reason": f"{adapter.tool} has no local MCP server",
                    }
                continue
            session = MCP(server_cmd, adapter.root, envs[key], out / f"{name}-{key}" / "mcp.stderr")
            started = session.started
            try:
                startup = session.initialize()
                save(out / f"{name}-{key}" / "mcp-schema.json", startup)
                startup_ms = (time.perf_counter() - started) * 1000
                recorder.record({"label": f"{name}-{key}-mcp-startup", "ok": True, "wall_ms": startup_ms})
                mcp_startup_status[key] = {"status": "measured", "wall_ms": startup_ms}
                mcp_sessions[key] = session
            except (BenchError, ValueError, OSError, KeyError) as exc:
                session.close()
                recorder.record({"label": f"{name}-{key}-mcp-failed", "ok": False,
                                 "wall_ms": (time.perf_counter() - started) * 1000,
                                 "error": str(exc), "semantic_status": "unverified"})
                mcp_startup_status[key] = {"status": "unverified", "error": str(exc)}
                for capability in ("references", "transitive_impact", "affected_tests"):
                    mcp_scores[key][capability] = {
                        "arm": key, "capability": capability, "status": "unverified", "error": str(exc),
                    }

        def mcp_step(arm: str, round_index: int, position: int) -> None:
            adapter = adapters[arm]
            session = mcp_sessions[arm]
            for capability in ("references", "transitive_impact", "affected_tests"):
                cases = repo_truth.get(capability, [])
                if capability == "references":
                    probe = adapter.references_call("probe", "probe.py")
                elif capability == "transitive_impact":
                    probe = adapter.impact_call("probe", 2)
                else:
                    probe = adapter.affected_tests_call(["probe"], 2)
                if probe is None:
                    mcp_scores[arm][capability] = {
                        "arm": arm, "capability": capability, "status": "not_measured",
                        "reason": f"no persistent MCP {capability} interface verified for {adapter.tool} in this harness",
                    }
                    continue
                case_rows: list[dict] = []
                unverified = capped = 0
                for case in cases:
                    if capability == "references":
                        call_spec = adapter.references_call(case["symbol"], case.get("target_file"), case.get("qualified_symbol"))
                    elif capability == "transitive_impact":
                        call_spec = adapter.impact_call(case["target"], case["depth"])
                    else:
                        call_spec = adapter.affected_tests_call(case["targets"], case["depth"])
                    assert call_spec is not None
                    load = os.getloadavg()
                    before = time.perf_counter()
                    raw_name = f"{len(recorder.records):05}-{name}-{arm}-mcp-{capability}-{case['id']}-r{round_index}.json"
                    try:
                        native = session.call(*call_spec)
                        elapsed = (time.perf_counter() - before) * 1000
                        save(out / raw_name, native)
                        rec = {"label": f"{name}-{arm}-mcp-{capability}-{case['id']}-r{round_index}",
                               "ok": True, "wall_ms": elapsed, "native": raw_name,
                               "output_bytes": (out / raw_name).stat().st_size}
                        row, verified = _evaluate_query_case(adapter.tool, capability, case, native, rec, raw_name)
                    except (BenchError, ValueError, OSError, KeyError) as exc:
                        elapsed = (time.perf_counter() - before) * 1000
                        rec = {"label": f"{name}-{arm}-mcp-{capability}-{case['id']}-r{round_index}",
                               "ok": False, "wall_ms": elapsed, "error": str(exc), "semantic_status": "unverified"}
                        row = {"id": case["id"], "status": "unverified", "error": str(exc), "native": raw_name}
                        verified = False
                    if row.get("status") == "unverified":
                        unverified += 1
                    elif row.get("incomplete"):
                        capped += 1
                    case_rows.append(row)
                    rec.update({"arm": arm, "tool": adapter.tool, "scenario": f"mcp-{capability}",
                                "round": round_index, "position": position, "loadavg": load, "verified": verified})
                    recorder.record(rec)
                    samples.append({k: rec[k] for k in ("arm", "scenario", "round", "position",
                                                        "wall_ms", "verified", "loadavg", "measurement_id")})
                if round_index == 0:
                    mcp_scores[arm][capability] = _summarize_capability(arm, capability, case_rows, unverified, capped)

        mcp_arm_names = [arm for arm in names if arm in mcp_sessions]
        mcp_orders = (counterbalanced_orders(mcp_arm_names, args.repeat)
                      if mcp_arm_names and args.repeat % len(mcp_arm_names) == 0
                      else [[arm for arm in order if arm in mcp_sessions] for order in live_orders])

        verifications: dict[str, str] = {}
        guards = [source_guard(adapters[key].root, baselines[key], out / f"{name}-{key}") for key in adapters]
        for guard in guards:
            guard.__enter__()
        try:
            executed_cli = run_rounds(live_orders, cli_and_edit_step)
            executed_mcp = run_rounds(mcp_orders, mcp_step) if mcp_arm_names else []
        finally:
            for session in mcp_sessions.values():
                session.close()
            for key, guard in zip(list(adapters), guards):
                try:
                    guard.__exit__(None, None, None)
                    verifications[key] = "unchanged"
                except BenchError as exc:
                    verifications[key] = str(exc)

        if executed_cli != live_orders:
            raise BenchError("executed CLI order differs from the planned schedule")
        if mcp_arm_names and executed_mcp != mcp_orders:
            raise BenchError("executed MCP order differs from the planned schedule")

        report["repositories"].append({
            "name": name,
            "ground_truth_kind": "pack" if is_pack else "synthetic",
            "commit_sha": repo_truth.get("commit_sha") if is_pack else None,
            "planned_orders": live_orders,
            "executed_orders": executed_cli,
            "planned_mcp_orders": mcp_orders if mcp_arm_names else [],
            "executed_mcp_orders": executed_mcp,
            "cold_build": cold_status,
            "edit_status": edit_status,
            "mcp_startup": mcp_startup_status,
            "source_verification": verifications,
            "cli_accuracy": cli_scores,
            "mcp_accuracy": mcp_scores,
        })
        recorder.checkpoint()
        print(f"{name} interleaved complete", flush=True)

    report["summary"] = summarize_latency(samples)
    save(out / "samples.json", samples)
    save(out / "interleaved.json", report)
    final = {key: binary_identity(config[key]) for key in names}
    save(out / "binaries-after.json", final)
    changed = [key for key in names if identities[key]["sha256"] != final[key]["sha256"]]
    if changed:
        raise BenchError(f"executable changed during campaign: {changed}; timings invalid")
    if any(value != "unchanged" for repo in report["repositories"] for value in repo["source_verification"].values()):
        raise BenchError("a corpus changed during the interleaved rounds; timings invalid")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--config", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--repeat", type=int, default=3)
    parser.add_argument("--mode", choices=("campaign", "edit-latency", "interleaved"), default="campaign")
    parser.add_argument("--seed", type=int, default=20261007,
                        help="edit-latency/interleaved: seed for the generated caller ground truth")
    args = parser.parse_args()
    if args.mode == "campaign" and not 3 <= args.repeat <= 20:
        parser.error("repeat must be between 3 and 20")
    config_path = args.config.resolve()
    config = json.loads(config_path.read_text())
    out = args.out.resolve()
    out.mkdir(parents=True, exist_ok=False)
    recorder = Recorder(out)
    save(out / "config.json", config)
    if args.mode == "edit-latency":
        return edit_latency(args, config, out, recorder)
    if args.mode == "interleaved":
        return interleaved_eval(args, config, out, recorder, config_dir=config_path.parent)
    configured_tools = [tool for tool in TOOLS if config.get(tool)]
    skipped_tools = [tool for tool in TOOLS if not config.get(tool)]
    if not configured_tools:
        raise BenchError("no tools configured in config")
    identities = {tool: binary_identity(config[tool]) for tool in configured_tools}
    save(out / "binaries.json", identities)
    checks: list[dict] = []
    corpus_manifests: dict[str, list[dict]] = {}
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
            with source_guard(root, baseline, state):
                fixtures = root / "audit_cases"
                fixtures.mkdir()
                for path, content in fixture_sources().items():
                    (fixtures / path).write_text(content)
                run(["git", "add", "--", "audit_cases"], cwd=root)
                save(state / "fixture-manifest.json", manifest(root))
                env = {key: value for key, value in os.environ.items() if key in (
                    "PATH", "HOME", "TMPDIR", "LANG", "LC_ALL", "USER", "LOGNAME", "SystemRoot")}
                env.update({"XDG_CONFIG_HOME": str(state / "config"), "XDG_CACHE_HOME": str(state / "cache"),
                            "XDG_DATA_HOME": str(state / "data"), "CBM_CACHE_DIR": str(state / "cbm"),
                            "DO_NOT_TRACK": "1", "NO_COLOR": "1", "CODEGRAPH_MCP_TOOLS": "search,callers"})
                adapter = Adapter(tool, config[tool], root, state, prefix)
                if tool == "devmap":
                    paths = recorder.command(prefix + "-paths", [adapter.binary, "--json", "paths", str(root)], root, env)
                    locations = recorder.read(paths)
                    if locations["root"] != str(root):
                        raise BenchError("DevMap resolved a different repository")
                    adapter.db = Path(locations["db_path"])
                cold = recorder.command(prefix + "-cold", adapter.build(True), root, env)
                if not cold["ok"]:
                    checks.append({"cell": prefix, "status": "index_failed"})
                    continue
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
                session = MCP(adapter.server(), root, env, state / "mcp.stderr")
                started = session.started
                try:
                    startup = session.initialize()
                    save(state / "mcp-schema.json", startup)
                    recorder.record({"label": prefix + "-mcp-startup", "ok": True,
                                     "wall_ms": (time.perf_counter() - started) * 1000})
                    queries = ["audit_" + Path(f).stem + "_leaf" for f in fixture_sources()] + ["audit_python_leaf"] * args.repeat
                    for query_index, query in enumerate(queries):
                        before = time.perf_counter()
                        native = session.call(*adapter.search_call(query))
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
                            _, absent = measure_search(recorder, adapter, prefix + "-check-empty", env, query, set())
                            setup_ok = setup_ok and empty["ok"] and absent.get("passed") is True
                            probe.write_bytes(original)
                        update = recorder.command(prefix + "-" + scenario, adapter.build(), root, env)
                        sample = recorder.command(prefix + "-check-" + scenario, adapter.search(query), root, env)
                        try:
                            expected = set() if scenario == "delete" else {(expected_path, query)}
                            checked = qualify_search(sample, tool, recorder.read(sample), expected)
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
    save(out / "summary.json", {
        label: {
            "n": len(values),
            "median_ms": statistics.median(values),
            "min_ms": min(values),
            "max_ms": max(values),
            "rel_spread": (max(values) - min(values)) / min(values) if min(values) > 0 else 0.0,
        }
        for label, values in groups.items()
    })
    save(out / "checks.json", checks)
    final_identities = {tool: binary_identity(config[tool]) for tool in configured_tools}
    save(out / "binaries-after.json", final_identities)
    changed = [tool for tool in configured_tools if identities[tool]["sha256"] != final_identities[tool]["sha256"]]
    save(out / "coverage.json", {"repositories": len(config["repositories"]), "tools": configured_tools,
        "skipped_arms": skipped_tools,
        "languages": len(fixture_sources()), "samples": len(recorder.records),
        "failed_invocations": sum(not r["ok"] for r in recorder.records),
        "invalid_or_incomplete_answers": sum(r.get("semantic_status") in ("incorrect", "incomplete", "unverified") for r in recorder.records),
        "binary_changes": changed, "provenance_valid": not changed,
        "source_preservation_valid": True,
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
