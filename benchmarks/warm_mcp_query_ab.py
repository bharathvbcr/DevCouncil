#!/usr/bin/env python3
"""Interleaved A/B of two DevMap executables on one long-lived MCP server.

Each round starts a fresh `devmap mcp` per arm (ABBA order) on the same store and
sends it the same impact and explore questions `--calls` times. The first call of
a round is reported apart from the rest: a server decodes a generation's edges for
its first graph question and answers the others from memory, so a build that never
fills that cache shows in the rest and not in the first. The arms must give the
same answers.

    python3 benchmarks/warm_mcp_query_ab.py --a BIN_A --b BIN_B --db STORE \\
        --symbol PATH::NAME --rounds 4 --calls 20 --out FILE.json
"""
from __future__ import annotations

import argparse
import hashlib
import json
from pathlib import Path
import re
import statistics
import subprocess
import time

ARMS = ("a", "b")
# How old a verdict is and how long a call took are not part of the answer.
VOLATILE = re.compile(r'"(?:verified_age_ms|elapsed_ms|duration_ms)":\s*[0-9.]+')


class Server:
    def __init__(self, binary: Path, db: Path) -> None:
        self.proc = subprocess.Popen([str(binary), "--db", str(db), "mcp"], stdin=subprocess.PIPE,
                                     stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
        self.sent = 0
        self.request("initialize", {"protocolVersion": "2025-06-18", "capabilities": {},
                                    "clientInfo": {"name": "bench", "version": "0"}})
        self.write({"jsonrpc": "2.0", "method": "notifications/initialized"})

    def write(self, frame: dict) -> None:
        assert self.proc.stdin is not None
        self.proc.stdin.write(json.dumps(frame).encode() + b"\n")
        self.proc.stdin.flush()

    def request(self, method: str, params: dict) -> dict:
        self.sent += 1
        self.write({"jsonrpc": "2.0", "id": self.sent, "method": method, "params": params})
        assert self.proc.stdout is not None
        for line in self.proc.stdout:
            reply = json.loads(line)
            if reply.get("id") == self.sent:
                return reply
        raise SystemExit(f"the server ended during {method}")

    def call(self, tool: str, arguments: dict) -> tuple[float, str]:
        begin = time.perf_counter()
        reply = self.request("tools/call", {"name": tool, "arguments": arguments})
        elapsed = (time.perf_counter() - begin) * 1000.0
        result = reply.get("result")
        if not result or result.get("isError"):
            raise SystemExit(f"{tool} failed: {json.dumps(reply)[:2000]}")
        return elapsed, VOLATILE.sub("", result["content"][0]["text"])

    def close(self) -> None:
        assert self.proc.stdin is not None
        self.proc.stdin.close()
        self.proc.wait(timeout=30)


def summarize(values: list[float]) -> dict:
    return {"n": len(values), "min_ms": round(min(values), 2),
            "median_ms": round(statistics.median(values), 2), "max_ms": round(max(values), 2)}


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--a", type=Path, required=True)
    parser.add_argument("--b", type=Path, required=True)
    parser.add_argument("--db", type=Path, required=True)
    parser.add_argument("--symbol", required=True)
    parser.add_argument("--rounds", type=int, default=4)
    parser.add_argument("--calls", type=int, default=20)
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    if args.rounds < 2 or args.rounds % 2 or args.calls < 2:
        parser.error("--rounds must be even and at least 2, --calls at least 2")
    binaries = {"a": args.a.resolve(), "b": args.b.resolve()}
    digests = {arm: hashlib.sha256(path.read_bytes()).hexdigest() for arm, path in binaries.items()}
    if digests["a"] == digests["b"]:
        parser.error("the two arms are the same executable")
    questions = {"devmap_impact": {"target": args.symbol, "depth": 3},
                 "devmap_explore": {"query": args.symbol}}

    report: dict = {"binaries": digests, "store_bytes": args.db.stat().st_size,
                    "symbol": args.symbol, "rounds": args.rounds, "calls": args.calls, "tools": {}}
    for tool, arguments in questions.items():
        first: dict[str, list[float]] = {arm: [] for arm in ARMS}
        rest: dict[str, list[float]] = {arm: [] for arm in ARMS}
        answers = set()
        for round_index in range(args.rounds):
            for arm in ARMS if round_index % 4 in (0, 3) else ARMS[::-1]:
                server = Server(binaries[arm], args.db.resolve())
                samples = [server.call(tool, arguments) for _ in range(args.calls)]
                server.close()
                first[arm].append(samples[0][0])
                rest[arm].extend(elapsed for elapsed, _ in samples[1:])
                answers.update(answer for _, answer in samples)
        if len(answers) != 1:
            raise SystemExit(f"{tool}: {len(answers)} different answers to one question")
        report["tools"][tool] = {arm: {"first": summarize(first[arm]), "rest": summarize(rest[arm])}
                                 for arm in ARMS}
    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(json.dumps(report, indent=2) + "\n")
    print(json.dumps(report["tools"], indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
