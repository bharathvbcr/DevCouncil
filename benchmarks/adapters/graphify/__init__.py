"""Graphify peer adapter plugin with CLI and stdio MCP support."""
from __future__ import annotations

import re
from pathlib import Path
from typing import Any

from ..base import (
    CommandSpec,
    HelpProbe,
    McpCallSpec,
    PeerAdapterPlugin,
    PeerCapabilities,
    PeerContext,
    PreflightSpec,
)


class GraphifyPlugin(PeerAdapterPlugin):
    name = "graphify"
    accuracy_name = "graphify"
    arm = "peer_graphify"
    label = "Graphify"
    peer_group = "local_graph"
    default_binary = "graphify"
    aliases = ()
    version_args = ("--version",)

    def capabilities(self) -> PeerCapabilities:
        return PeerCapabilities(
            cli_search=True,
            cli_callers=True,
            mcp_server=True,
            incremental_edit=True,
            daemon_mode=False,
        )

    def env_overrides(self, state: Path) -> dict[str, str]:
        return {
            "GRAPHIFY_HOME": str(state / "graphify"),
            "GRAPHIFY_QUERY_LOG_DISABLE": "1",
        }

    def preflight_spec(self, ctx: PeerContext | None = None) -> PreflightSpec:
        return PreflightSpec(
            version_args=("--version",),
            help_probes=(
                HelpProbe(("--help",), ("extract", "explain", "affected"), "top-level subcommands"),
                HelpProbe(("extract", "--help"), ("--code-only", "--no-cluster"), "extract flags"),
                HelpProbe(("affected", "--help"), ("--relation", "--depth", "--graph"), "affected flags"),
            ),
            required_mcp_tools=("get_node", "get_neighbors"),
        )

    def build_command(self, ctx: PeerContext, *, cold: bool = False) -> CommandSpec:
        return CommandSpec(
            argv=[ctx.binary, "extract", str(ctx.root), "--code-only", "--no-cluster"],
            cwd=ctx.root,
        )

    def search_command(self, ctx: PeerContext, query: str) -> CommandSpec:
        return CommandSpec(
            argv=[ctx.binary, "explain", query, "--graph", str(ctx.root / "graphify-out" / "graph.json")],
            cwd=ctx.root,
        )

    def callers_requalified(self, ctx: PeerContext, symbol: str, payload: Any) -> str | None:
        text = payload.get("native_text", "") if isinstance(payload, dict) else ""
        # `  <file or L<line>>\n    id: <node id>`, one pair per candidate.
        ids = dict(re.findall(r"^  (\S.*)\n    id: (\S+)$", text, re.M))
        if f"L{ctx.def_line}" in ids:
            return ids[f"L{ctx.def_line}"]
        return f"{ctx.def_file}::{symbol}" if ctx.def_file else None

    def impact_candidates(self, payload: Any, symbol: str) -> list[tuple[str, str]]:
        text = payload.get("native_text", "") if isinstance(payload, dict) else ""
        return re.findall(r"^  (\S.*)\n    id: (\S+)$", text, re.M)

    def impact_files(self, payload: Any, source_files: list[str], root: Path) -> set[str]:
        text = payload["native_text"]
        if not text.startswith("Affected nodes for"):
            raise ValueError(f"Graphify named no affected nodes: {text.strip()[:200]}")
        rows = [line for line in text.splitlines() if line.startswith("- ")]
        # `- name() [calls] path/to/file.py:L68,L69`
        found = [re.search(r"\] (\S.*?):L\d+(?:,L\d+)*$", line) for line in rows]
        if None in found or not (rows or "No affected nodes found." in text):
            raise ValueError(f"unrecognized Graphify answer: {text[:200]}")
        return {match[1] for match in found if match}

    def callers_command(self, ctx: PeerContext, symbol: str) -> CommandSpec:
        argv = self.impact_command(ctx, symbol, depth=1).argv
        return CommandSpec(argv=[*argv[:3], "--relation", "calls", *argv[3:]], cwd=ctx.root)

    def impact_command(
        self, ctx: PeerContext, symbol: str, *, depth: int = 3
    ) -> CommandSpec:
        return CommandSpec(
            argv=[
                ctx.binary, "affected", symbol,
                "--depth", str(max(1, int(depth))),
                "--graph", str(ctx.root / "graphify-out" / "graph.json"),
            ],
            cwd=ctx.root,
        )

    def server_command(self, ctx: PeerContext) -> CommandSpec:
        return CommandSpec(
            # Ships as its own entry point, installed by the graphifyy[mcp] extra.
            argv=[str(Path(ctx.binary).with_name("graphify-mcp")), str(ctx.root / "graphify-out" / "graph.json")],
            cwd=ctx.root,
        )

    def search_mcp(self, ctx: PeerContext, query: str) -> McpCallSpec:
        return McpCallSpec("get_node", {"label": query})

    def callers_mcp(self, ctx: PeerContext, symbol: str) -> McpCallSpec:
        return McpCallSpec("get_neighbors", {"label": symbol, "relation": "calls"})


PLUGIN = GraphifyPlugin()
