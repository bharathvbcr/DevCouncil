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
    detect_repo_language,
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

    if isinstance(unwrapped, dict) and unwrapped and all(isinstance(v, dict) for v in unwrapped.values()):
        # 2.x: {file: {kind: [reference, ...]}}
        for path in unwrapped:
            _add(path)
    elif isinstance(unwrapped, dict):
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
        return {
            "SERENA_HOME": str(state / "serena"),
            # It launches pinned language servers through uvx. A private cache would
            # charge their download to the index, so use the one they were installed in.
            "UV_CACHE_DIR": os.environ.get("UV_CACHE_DIR", str(Path.home() / ".cache" / "uv")),
            # uv asks the package index again once its cached answer is a few minutes
            # old, and the isolated environment has no network.
            "UV_OFFLINE": "1",
        }

    def start_commands(self, ctx: PeerContext) -> list[CommandSpec]:
        # Servers not run through uvx are installed under SERENA_HOME: share those too.
        shared = os.environ.get("SERENA_LANGUAGE_SERVERS")
        if not shared:
            return []
        home = ctx.state / "serena"
        return [
            CommandSpec(argv=["mkdir", "-p", str(home)], cwd=ctx.root),
            CommandSpec(argv=["ln", "-sfn", shared, str(home / "language_servers")], cwd=ctx.root),
        ]

    def preflight_spec(self, ctx: PeerContext | None = None) -> PreflightSpec:
        return PreflightSpec(
            version_args=("--version",),
            help_probes=(
                HelpProbe(("--help",), ("project", "start-mcp-server"), "top-level subcommands"),
                HelpProbe(("project", "--help"), ("index",), "project index subcommand"),
                HelpProbe(("start-mcp-server", "--help"), ("--project", "--agent-interface"), "start-mcp-server flags"),
            ),
            required_mcp_tools=("find_symbol", "find_referencing_symbols"),
        )

    def build_command(self, ctx: PeerContext, *, cold: bool = False) -> CommandSpec:
        return CommandSpec(
            argv=[
                ctx.binary, "project", "index", str(ctx.root),
                # Unset, it prompts for each language found and dies on a closed stdin.
                "--language", detect_repo_language(ctx.root, explicit=ctx.language),
            ],
            cwd=ctx.root,
        )

    def server_command(self, ctx: PeerContext) -> CommandSpec:
        return CommandSpec(
            argv=[
                ctx.binary, "start-mcp-server", "--project", str(ctx.root),
                # 2.x defaults to a single Python REPL tool.
                "--agent-interface", "tools",
                "--enable-web-dashboard", "false", "--open-web-dashboard", "false",
            ],
            cwd=ctx.root,
        )

    def search_mcp(self, ctx: PeerContext, query: str) -> McpCallSpec:
        return McpCallSpec("find_symbol", {"name_path_pattern": query})

    def callers_mcp(self, ctx: PeerContext, symbol: str) -> McpCallSpec:
        args: dict[str, Any] = {"name_path": symbol}
        if ctx.def_file:
            args["relative_path"] = ctx.def_file
        return McpCallSpec("find_referencing_symbols", args)

    def callers_mcp_after_search(self, ctx: PeerContext, symbol: str, found: Any) -> McpCallSpec | None:
        # find_referencing_symbols requires the defining file; find_symbol returns it.
        rows = unwrap_mcp_result(found)
        if not isinstance(rows, list):
            raise ValueError("Serena find_symbol returned no symbol list")
        exact = [
            row for row in rows
            if isinstance(row, dict) and str(row.get("name_path", "")).rsplit("/", 1)[-1] == symbol
        ]
        if len(exact) > 1 and ctx.def_file:
            exact = [row for row in exact if row.get("relative_path") == ctx.def_file
                     and row.get("kind") not in ("Variable", "Constant")]
        if len(exact) != 1:
            raise ValueError(f"Serena find_symbol matched {len(exact)} definitions of {symbol!r}")
        return McpCallSpec(
            "find_referencing_symbols",
            {"name_path": exact[0]["name_path"], "relative_path": exact[0]["relative_path"]},
        )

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
