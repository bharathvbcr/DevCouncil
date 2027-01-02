"""DevMap internal adapter plugin."""
from __future__ import annotations

from pathlib import Path

from ..base import (
    CommandSpec,
    HelpProbe,
    McpCallSpec,
    PeerAdapterPlugin,
    PeerCapabilities,
    PeerContext,
    PreflightSpec,
)


class DevMapPlugin(PeerAdapterPlugin):
    name = "devmap"
    accuracy_name = "devmap"
    arm = "devmap"
    label = "DevMap"
    peer_group = "internal"
    default_binary = "devmap"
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

    def preflight_spec(self, ctx: PeerContext | None = None) -> PreflightSpec:
        return PreflightSpec(
            version_args=("--version",),
            help_probes=(
                HelpProbe(("--help",), ("build", "search", "impact", "mcp"), "top-level subcommands"),
                HelpProbe(("search", "--help"), ("--budget",), "search flags"),
                HelpProbe(("impact", "--help"), ("--depth", "--budget"), "impact flags"),
            ),
            required_mcp_tools=("devmap_search", "devmap_impact"),
        )

    def build_command(self, ctx: PeerContext, *, cold: bool = False) -> CommandSpec:
        return CommandSpec(
            argv=[ctx.binary, "--db", str(ctx.db), "--json", "--progress", "never", "build", str(ctx.root)],
            cwd=ctx.root,
        )

    def search_command(
        self, ctx: PeerContext, query: str, path_prefix: str | None = None
    ) -> CommandSpec:
        argv = [ctx.binary, "--db", str(ctx.db), "--json", "search", query, "--budget", "10000"]
        if path_prefix:
            argv.extend(["--path", path_prefix])
        return CommandSpec(
            argv=argv,
            cwd=ctx.root,
        )

    def callers_command(self, ctx: PeerContext, symbol: str) -> CommandSpec:
        return CommandSpec(
            argv=[ctx.binary, "--db", str(ctx.db), "--json", "impact", symbol, "--depth", "1", "--budget", "100000"],
            cwd=ctx.root,
        )

    def server_command(self, ctx: PeerContext) -> CommandSpec:
        return CommandSpec(
            argv=[ctx.binary, "--db", str(ctx.db), "mcp", "--root", str(ctx.root)],
            cwd=ctx.root,
        )

    def search_mcp(self, ctx: PeerContext, query: str) -> McpCallSpec:
        return McpCallSpec("devmap_search", {"query": query, "repo_path": str(ctx.root), "budget": 10000})

    def callers_mcp(self, ctx: PeerContext, symbol: str) -> McpCallSpec:
        return McpCallSpec("devmap_impact", {"symbol": symbol, "repo_path": str(ctx.root), "depth": 1, "budget": 100000})


PLUGIN = DevMapPlugin()
