"""GitNexus peer adapter plugin with CLI and stdio MCP support."""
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


class GitNexusPlugin(PeerAdapterPlugin):
    name = "gitnexus"
    accuracy_name = "gitnexus"
    arm = "peer_gitnexus"
    label = "GitNexus"
    peer_group = "local_graph"
    default_binary = "gitnexus"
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
        return {"GITNEXUS_HOME": str(state / "gitnexus-home")}

    def preflight_spec(self, ctx: PeerContext | None = None) -> PreflightSpec:
        return PreflightSpec(
            version_args=("--version",),
            help_probes=(
                HelpProbe(("--help",), ("analyze", "context", "mcp"), "top-level subcommands"),
                HelpProbe(("analyze", "--help"), ("--index-only", "--name"), "analyze flags"),
                HelpProbe(("context", "--help"), ("-r", "-l", "--content"), "context flags"),
            ),
            required_mcp_tools=("context", "impact"),
        )

    def build_command(self, ctx: PeerContext, *, cold: bool = False) -> CommandSpec:
        return CommandSpec(
            argv=[ctx.binary, "analyze", str(ctx.root), "--index-only", "--name", ctx.project],
            cwd=ctx.root,
        )

    def search_command(self, ctx: PeerContext, query: str) -> CommandSpec:
        return CommandSpec(
            argv=[ctx.binary, "context", query, "-r", str(ctx.root), "-l", "100", "--content"],
            cwd=ctx.root,
        )

    def callers_command(self, ctx: PeerContext, symbol: str) -> CommandSpec:
        return CommandSpec(
            argv=[ctx.binary, "context", symbol, "-r", str(ctx.root), "-l", str(CALLERS_LIMIT), "--content"],
            cwd=ctx.root,
        )

    def server_command(self, ctx: PeerContext) -> CommandSpec:
        return CommandSpec(argv=[ctx.binary, "mcp"], cwd=ctx.root)

    def search_mcp(self, ctx: PeerContext, query: str) -> McpCallSpec:
        return McpCallSpec("context", {"name": query, "repo": ctx.project})

    def callers_mcp(self, ctx: PeerContext, symbol: str) -> McpCallSpec:
        return McpCallSpec("impact", {"target": symbol, "direction": "upstream", "repo": ctx.project})


PLUGIN = GitNexusPlugin()
