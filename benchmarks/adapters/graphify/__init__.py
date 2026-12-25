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

    def callers_command(self, ctx: PeerContext, symbol: str) -> CommandSpec:
        return self.impact_command(ctx, symbol, depth=1)

    def impact_command(
        self, ctx: PeerContext, symbol: str, *, depth: int = 3
    ) -> CommandSpec:
        return CommandSpec(
            argv=[
                ctx.binary, "affected", symbol,
                "--relation", "calls",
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
