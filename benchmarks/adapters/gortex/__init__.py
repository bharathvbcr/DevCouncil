"""Gortex peer adapter plugin with CLI and stdio MCP support."""
from __future__ import annotations

from pathlib import Path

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


class GortexPlugin(PeerAdapterPlugin):
    name = "gortex"
    accuracy_name = "gortex"
    arm = "peer_gortex"
    label = "Gortex"
    peer_group = "local_graph"
    default_binary = "gortex"
    aliases = ()
    version_args = ("version",)

    def capabilities(self) -> PeerCapabilities:
        return PeerCapabilities(
            cli_search=True,
            cli_callers=True,
            mcp_server=True,
            incremental_edit=True,
            daemon_mode=True,
        )

    def env_overrides(self, state: Path) -> dict[str, str]:
        return {"GORTEX_HOME": str(state / "gortex")}

    def preflight_spec(self, ctx: PeerContext | None = None) -> PreflightSpec:
        return PreflightSpec(
            version_args=("version",),
            help_probes=(
                HelpProbe(("--help",), ("call", "query", "mcp"), "top-level subcommands"),
                HelpProbe(("query", "--help"), ("symbol", "callers"), "query subcommands"),
            ),
            required_mcp_tools=("search_symbols", "get_callers"),
        )

    def build_command(self, ctx: PeerContext, *, cold: bool = False) -> CommandSpec:
        return CommandSpec(
            argv=[ctx.binary, "call", "reindex_repository", "--arg", f"path={ctx.root}"],
            cwd=ctx.root,
        )

    def search_command(self, ctx: PeerContext, query: str) -> CommandSpec:
        return CommandSpec(
            argv=[
                ctx.binary, "query", "symbol", query,
                "--index", str(ctx.root),
                "--format", "json",
                "--limit", "100",
            ],
            cwd=ctx.root,
        )

    def callers_command(self, ctx: PeerContext, symbol: str) -> CommandSpec:
        return CommandSpec(
            argv=[
                ctx.binary, "query", "callers", symbol,
                "--index", str(ctx.root),
                "--format", "json",
                "--depth", "1",
                "--limit", str(CALLERS_LIMIT),
            ],
            cwd=ctx.root,
        )

    def server_command(self, ctx: PeerContext) -> CommandSpec:
        return CommandSpec(argv=[ctx.binary, "mcp"], cwd=ctx.root)

    def search_mcp(self, ctx: PeerContext, query: str) -> McpCallSpec:
        return McpCallSpec("search_symbols", {"query": query, "limit": 100})

    def callers_mcp(self, ctx: PeerContext, symbol: str) -> McpCallSpec:
        return McpCallSpec("get_callers", {"symbol": symbol, "depth": 1, "limit": CALLERS_LIMIT})


PLUGIN = GortexPlugin()
