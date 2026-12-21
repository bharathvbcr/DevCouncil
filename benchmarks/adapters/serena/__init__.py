"""Serena peer adapter plugin (serena project index + stdio MCP server)."""
from __future__ import annotations

import os
from pathlib import Path
import time
from typing import Any, Callable

from ..base import (
    CommandSpec,
    HelpProbe,
    McpCallSpec,
    PeerAdapterPlugin,
    PeerCapabilities,
    PeerContext,
    PreflightSpec,
)
from ..mcp_stdio import McpStdioClient, McpStdioError, unwrap_mcp_result


def _extract_serena_files(payload: Any, worktree: Path, def_file: str) -> list[str]:
    unwrapped = unwrap_mcp_result(payload)
    files: set[str] = set()
    wt_resolved = worktree.resolve()

    def _add(raw: Any) -> None:
        if not isinstance(raw, str) or not raw.strip():
            return
        cleaned = raw.strip().replace("\\", "/")
        p = Path(cleaned)
        if p.is_absolute():
            try:
                rel = p.resolve().relative_to(wt_resolved).as_posix()
            except ValueError:
                return
        else:
            rel = cleaned.lstrip("./")
        if rel and not rel.startswith("../") and rel != def_file:
            files.add(rel)

    if isinstance(unwrapped, dict):
        for key in ("references", "symbols", "results", "items"):
            rows = unwrapped.get(key)
            if isinstance(rows, list):
                for row in rows:
                    if isinstance(row, dict):
                        for fkey in ("relative_path", "file_path", "file", "path"):
                            _add(row.get(fkey))
    elif isinstance(unwrapped, list):
        for row in unwrapped:
            if isinstance(row, dict):
                for fkey in ("relative_path", "file_path", "file", "path"):
                    _add(row.get(fkey))
    return sorted(files)


class SerenaPlugin(PeerAdapterPlugin):
    name = "serena"
    accuracy_name = "serena"
    arm = "peer_serena"
    label = "Serena"
    peer_group = "code_intelligence"
    default_binary = "serena"
    aliases = ()
    version_args = ("--version",)

    def capabilities(self) -> PeerCapabilities:
        return PeerCapabilities(
            cli_search=False,
            cli_callers=False,
            mcp_server=True,
            incremental_edit=False,
            daemon_mode=False,
        )

    def env_overrides(self, state: Path) -> dict[str, str]:
        return {"SERENA_HOME": str(state / "serena")}

    def preflight_spec(self, ctx: PeerContext | None = None) -> PreflightSpec:
        return PreflightSpec(
            version_args=("--version",),
            help_probes=(
                HelpProbe(("--help",), ("project", "start-mcp-server"), "top-level subcommands"),
                HelpProbe(("project", "--help"), ("index",), "project index subcommand"),
                HelpProbe(("start-mcp-server", "--help"), ("--project",), "start-mcp-server flags"),
            ),
            required_mcp_tools=("find_symbol", "find_referencing_symbols"),
        )

    def build_command(self, ctx: PeerContext, *, cold: bool = False) -> CommandSpec:
        return CommandSpec(
            argv=[ctx.binary, "project", "index", str(ctx.root)],
            cwd=ctx.root,
        )

    def server_command(self, ctx: PeerContext) -> CommandSpec:
        return CommandSpec(
            argv=[ctx.binary, "start-mcp-server", "--project", str(ctx.root)],
            cwd=ctx.root,
        )

    def search_mcp(self, ctx: PeerContext, query: str) -> McpCallSpec:
        return McpCallSpec("find_symbol", {"name_path_pattern": query})

    def callers_mcp(self, ctx: PeerContext, symbol: str) -> McpCallSpec:
        args: dict[str, Any] = {"name_path": symbol}
        if ctx.def_file:
            args["relative_path"] = ctx.def_file
        return McpCallSpec("find_referencing_symbols", args)

    def execute_blast_callers(
        self,
        ctx: PeerContext,
        symbol: str,
        def_file: str,
        run_subprocess: Callable[[list[str], Path, dict[str, str], float], Any],
        *,
        timeout: float = 120.0,
    ) -> dict[str, Any]:
        """Run Serena callers via stdio MCP (`serena start-mcp-server --project <wt>`)."""
        server_spec = self.server_command(ctx)
        call_spec = self.callers_mcp(
            PeerContext(
                binary=ctx.binary,
                root=ctx.root,
                state=ctx.state,
                project=ctx.project,
                def_file=def_file,
                language=ctx.language,
            ),
            symbol,
        )
        env = {
            **os.environ,
            "GIT_TERMINAL_PROMPT": "0",
            "GIT_CONFIG_GLOBAL": "/dev/null",
            "GOPROXY": "off",
            "CARGO_NET_OFFLINE": "true",
            "NO_PROXY": "*",
            **self.env_overrides(ctx.state),
        }
        t0 = time.perf_counter()
        try:
            with McpStdioClient(server_spec.argv, ctx.root, env) as client:
                client.initialize(timeout=min(timeout, 30.0))
                raw = client.call_tool(call_spec.tool, call_spec.arguments, timeout=timeout)
            wall = time.perf_counter() - t0
            files = _extract_serena_files(raw, ctx.root, def_file)
            return {"ok": True, "error": None, "files": files, "wall_s": wall}
        except (McpStdioError, OSError) as exc:
            return {
                "ok": False,
                "error": str(exc)[-300:],
                "files": [],
                "wall_s": time.perf_counter() - t0,
            }


PLUGIN = SerenaPlugin()
