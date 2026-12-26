"""CodeGraph peer adapter plugin."""
from __future__ import annotations

from pathlib import Path
from typing import Any

from ..base import (
    CALLERS_LIMIT,
    CommandSpec,
    HelpProbe,
    McpCallSpec,
    PeerAdapterPlugin,
    PeerCapabilities,
    PeerContext,
    PreflightSpec,
)


class CodeGraphPlugin(PeerAdapterPlugin):
    name = "codegraph"
    accuracy_name = "codegraph"
    arm = "peer_codegraph"
    label = "CodeGraph"
    peer_group = "local_graph"
    default_binary = "codegraph"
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
            "XDG_CACHE_HOME": str(state / "cache"),
            "CODEGRAPH_MCP_TOOLS": "search,callers",
        }

    def preflight_spec(self, ctx: PeerContext | None = None) -> PreflightSpec:
        return PreflightSpec(
            version_args=("--version",),
            help_probes=(
                HelpProbe(("--help",), ("init", "sync", "query", "callers", "serve"), "top-level subcommands"),
                HelpProbe(("callers", "--help"), ("--path", "--limit", "--json"), "callers flags"),
            ),
            required_mcp_tools=("codegraph_search", "codegraph_callers"),
        )

    def build_command(self, ctx: PeerContext, *, cold: bool = False) -> CommandSpec:
        argv = [ctx.binary, "init" if cold else "sync", str(ctx.root)]
        if cold:
            argv.append("--yes")
        return CommandSpec(argv=argv, cwd=ctx.root)

    def search_command(self, ctx: PeerContext, query: str) -> CommandSpec:
        return CommandSpec(
            argv=[ctx.binary, "query", query, "--path", str(ctx.root), "--limit", "100", "--json"],
            cwd=ctx.root,
        )

    def callers_command(self, ctx: PeerContext, symbol: str) -> CommandSpec:
        return CommandSpec(
            argv=[ctx.binary, "callers", symbol, "--path", str(ctx.root), "--limit", str(CALLERS_LIMIT), "--json"],
            cwd=ctx.root,
        )

    def impact_command(self, ctx: PeerContext, symbol: str, *, depth: int = 3) -> CommandSpec:
        return CommandSpec(
            argv=[ctx.binary, "impact", symbol, "--path", str(ctx.root), "--depth", str(depth), "--json",
                  *(["--file", ctx.def_file] if ctx.def_file else [])],
            cwd=ctx.root,
        )

    def impact_files(self, payload: Any, source_files: list[str], root: Path) -> set[str]:
        return {row["filePath"] for row in payload["affected"]}

    def server_command(self, ctx: PeerContext) -> CommandSpec:
        return CommandSpec(
            argv=[ctx.binary, "serve", "--mcp", "--path", str(ctx.root), "--no-watch"],
            cwd=ctx.root,
        )

    def search_mcp(self, ctx: PeerContext, query: str) -> McpCallSpec:
        return McpCallSpec("codegraph_search", {"query": query, "projectPath": str(ctx.root), "limit": 100})

    def callers_mcp(self, ctx: PeerContext, symbol: str) -> McpCallSpec:
        return McpCallSpec("codegraph_callers", {"symbol": symbol, "projectPath": str(ctx.root), "limit": CALLERS_LIMIT})


PLUGIN = CodeGraphPlugin()
