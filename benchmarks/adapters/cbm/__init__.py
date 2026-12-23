"""codebase-memory-mcp (CBM) peer adapter plugin with persistent CBM_CACHE_DIR."""
from __future__ import annotations

from pathlib import Path
import re

from ..base import (
    CommandSpec,
    HelpProbe,
    McpCallSpec,
    PeerAdapterPlugin,
    PeerCapabilities,
    PeerContext,
    PreflightSpec,
)


class CbmPlugin(PeerAdapterPlugin):
    name = "cbm"
    accuracy_name = "codebase-memory-mcp"
    arm = "peer_codebase_memory_mcp"
    label = "codebase-memory-mcp"
    peer_group = "local_graph"
    default_binary = "codebase-memory-mcp"
    aliases = ("cbm",)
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
        return {"CBM_CACHE_DIR": str(state / "cbm")}

    def preflight_spec(self, ctx: PeerContext | None = None) -> PreflightSpec:
        return PreflightSpec(
            version_args=("--version",),
            help_probes=(
                HelpProbe(("--help",), ("cli",), "cli subcommand"),
                HelpProbe(("cli", "--help"), ("index_repository", "search_graph", "trace_call_path"), "cli operations"),
                HelpProbe(("cli", "index_repository", "--help"), ("--repo-path", "--name", "--persistence"), "index_repository flags"),
            ),
            required_mcp_tools=("search_graph", "trace_call_path"),
        )

    def build_command(self, ctx: PeerContext, *, cold: bool = False) -> CommandSpec:
        # Persist index into isolated CBM_CACHE_DIR so subsequent CLI/MCP queries observe it.
        persistence = "true" if ctx.cbm_persistence else "false"
        return CommandSpec(
            argv=[
                ctx.binary, "cli", "index_repository",
                "--repo-path", str(ctx.root),
                "--name", ctx.project,
                "--mode", "full",
                "--persistence", persistence,
            ],
            cwd=ctx.root,
        )

    def search_command(self, ctx: PeerContext, query: str) -> CommandSpec:
        return CommandSpec(
            argv=[
                ctx.binary, "cli", "search_graph",
                "--project", ctx.project,
                "--name-pattern", "^" + re.escape(query) + "$",
                "--format", "json",
                "--limit", "100",
            ],
            cwd=ctx.root,
        )

    def callers_command(self, ctx: PeerContext, symbol: str) -> CommandSpec:
        return self.impact_command(ctx, symbol, depth=1)

    def impact_command(
        self, ctx: PeerContext, symbol: str, *, depth: int = 3
    ) -> CommandSpec:
        return CommandSpec(
            argv=[
                ctx.binary, "cli", "trace_call_path",
                "--project", ctx.project,
                "--function-name", symbol,
                "--direction", "inbound",
                "--depth", str(max(1, int(depth))),
                "--format", "json",
            ],
            cwd=ctx.root,
        )

    def server_command(self, ctx: PeerContext) -> CommandSpec:
        return CommandSpec(argv=[ctx.binary], cwd=ctx.root)

    def search_mcp(self, ctx: PeerContext, query: str) -> McpCallSpec:
        return McpCallSpec(
            "search_graph",
            {
                "project": ctx.project,
                "name_pattern": "^" + re.escape(query) + "$",
                "format": "json",
                "limit": 100,
            },
        )

    def callers_mcp(self, ctx: PeerContext, symbol: str) -> McpCallSpec:
        return McpCallSpec(
            "trace_call_path",
            {
                "project": ctx.project,
                "function_name": symbol,
                "direction": "inbound",
                "depth": 1,
            },
        )


PLUGIN = CbmPlugin()
