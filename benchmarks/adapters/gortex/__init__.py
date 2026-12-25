"""Gortex peer adapter plugin with CLI and stdio MCP support."""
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
        return {
            "GORTEX_HOME": str(state / "gortex"),
            # The store and the daemon socket follow XDG, not GORTEX_HOME.
            "XDG_CONFIG_HOME": str(state / "config"),
            "XDG_CACHE_HOME": str(state / "cache"),
            "XDG_DATA_HOME": str(state / "data"),
        }

    def preflight_spec(self, ctx: PeerContext | None = None) -> PreflightSpec:
        return PreflightSpec(
            version_args=("version",),
            help_probes=(
                HelpProbe(("--help",), ("call", "query", "mcp", "track", "daemon"), "top-level subcommands"),
                HelpProbe(("query", "--help"), ("symbol", "callers"), "query subcommands"),
            ),
            required_mcp_tools=("search", "relations"),
        )

    def start_commands(self, ctx: PeerContext) -> list[CommandSpec]:
        # Every query goes through this daemon; without it each call exits 1.
        return [CommandSpec(argv=[ctx.binary, "daemon", "start", "--detach"], cwd=ctx.root)]

    def ready_command(self, ctx: PeerContext) -> CommandSpec:
        # `track` ignores --loading-wait while the new daemon opens its store.
        return CommandSpec(argv=[ctx.binary, "daemon", "status"], cwd=ctx.root)

    def stop_commands(self, ctx: PeerContext) -> list[CommandSpec]:
        return [CommandSpec(argv=[ctx.binary, "daemon", "stop"], cwd=ctx.root)]

    def build_command(self, ctx: PeerContext, *, cold: bool = False) -> CommandSpec:
        if cold:
            return CommandSpec(
                argv=[ctx.binary, "track", str(ctx.root), "--name", ctx.project, "--wait"],
                cwd=ctx.root,
            )
        return CommandSpec(
            argv=[
                ctx.binary, "call", "reindex_repository",
                "--arg", f"path={ctx.root}", "--index", str(ctx.root),
            ],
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
        return self._query(ctx, "callers", symbol, depth=1)

    def callers_requalified(self, ctx: PeerContext, symbol: str, payload: Any) -> str | None:
        rows = payload.get("candidates") if isinstance(payload, dict) and payload.get("ambiguous") else None
        # Candidate paths start with the repository's own name.
        ids = [row["id"] for row in rows or [] if row["kind"] in ("function", "method")
               and row["name"] == symbol and row["file_path"].partition("/")[2] == ctx.def_file]
        return ids[0] if len(ids) == 1 else None

    def impact_candidates(self, payload: Any, symbol: str) -> list[tuple[str, str]]:
        # `annotation::python::x` is a use of the decorator x, not a definition.
        return [(row["file_path"].removeprefix(row.get("repo_prefix", "") + "/"), row["id"])
                for row in payload.get("results") or []
                if row["name"] == symbol and row["kind"] != "param" and "/annotation::" not in row["id"]]

    def impact_files(self, payload: Any, source_files: list[str], root: Path) -> set[str]:
        prefixes = {node["id"]: node.get("repo_prefix", "") for node in payload["nodes"]}
        sources = {edge["from"] for edge in payload["edges"]}
        return {src.split("::", 1)[0].removeprefix(prefixes.get(src, "") + "/") for src in sources}

    def impact_command(self, ctx: PeerContext, symbol: str, *, depth: int = 3) -> CommandSpec:
        # Its blast radius takes an id only, and is empty for a bare name.
        return self._query(ctx, "dependents" if "::" in symbol else "symbol", symbol, depth=depth)

    def _query(self, ctx: PeerContext, operation: str, symbol: str, *, depth: int) -> CommandSpec:
        return CommandSpec(
            argv=[
                ctx.binary, "query", operation, symbol,
                "--index", str(ctx.root),
                "--format", "json",
                "--depth", str(depth),
                "--limit", str(CALLERS_LIMIT),
            ],
            cwd=ctx.root,
        )

    def server_command(self, ctx: PeerContext) -> CommandSpec:
        # It serves the repository its parent process stands in, as an editor would, not
        # its own directory. The shell is that parent; `exit` keeps it from exec'ing.
        return CommandSpec(argv=["sh", "-c", '"$0" "$@"; exit $?', ctx.binary, "mcp"], cwd=ctx.root)

    def search_mcp(self, ctx: PeerContext, query: str) -> McpCallSpec:
        return McpCallSpec("search", {"operation": "symbols", "query": query, "options": {"limit": 100}})

    def callers_mcp(self, ctx: PeerContext, symbol: str) -> McpCallSpec:
        return McpCallSpec("relations", {
            "operation": "callers", "target": {"symbol": symbol},
            "options": {"depth": 1, "limit": CALLERS_LIMIT},
        })


PLUGIN = GortexPlugin()
