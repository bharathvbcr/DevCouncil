"""Serena peer adapter plugin (serena project index + stdio MCP server)."""
from __future__ import annotations

import os
from pathlib import Path
import re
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

_SERENA_MAX_HOPS = 3
_SERENA_CALLBACK_RE = re.compile(r"(?:/[^/]*\(\) callback(?:\[\d+\])?)+$")


def _normalize_serena_path(raw: Any, wt_resolved: Path) -> str | None:
    if not isinstance(raw, str) or not raw.strip():
        return None
    cleaned = raw.strip().replace("\\", "/")
    p = Path(cleaned)
    if p.is_absolute():
        try:
            rel = p.resolve().relative_to(wt_resolved).as_posix()
        except ValueError:
            return None
    else:
        rel = cleaned.lstrip("./")
    if not rel or rel.startswith("../"):
        return None
    return rel


def _extract_serena_references(payload: Any, worktree: Path) -> tuple[set[str], list[tuple[str, str]]]:
    """Extract referencing file paths and `(name_path, relative_path)` caller symbols."""
    unwrapped = unwrap_mcp_result(payload)
    files: set[str] = set()
    next_symbols: list[tuple[str, str]] = []
    wt_resolved = worktree.resolve()

    if isinstance(unwrapped, dict) and unwrapped and all(isinstance(v, dict) for v in unwrapped.values()):
        # 2.x: {file: {kind: [reference, ...]}}
        for raw_path, kinds in unwrapped.items():
            rel = _normalize_serena_path(raw_path, wt_resolved)
            if rel:
                files.add(rel)
            if not rel:
                continue
            for kind, refs in kinds.items():
                if not isinstance(refs, list):
                    continue
                for ref in refs:
                    if not isinstance(ref, dict):
                        continue
                    name_path = ref.get("name_path")
                    if not isinstance(name_path, str) or not name_path.strip():
                        continue
                    if kind in ("Function", "Method", "Constructor"):
                        cleaned = _SERENA_CALLBACK_RE.sub("", name_path.strip())
                        if cleaned and "() callback" not in cleaned:
                            next_symbols.append((cleaned, rel))
                    elif kind in ("Variable", "Constant") and "/" in name_path:
                        parent = name_path.strip().rpartition("/")[0]
                        if parent:
                            next_symbols.append((parent, rel))
    else:
        rows: list[Any] = []
        if isinstance(unwrapped, dict):
            for key in ("references", "symbols", "results", "items"):
                val = unwrapped.get(key)
                if isinstance(val, list):
                    rows.extend(val)
        elif isinstance(unwrapped, list):
            rows = unwrapped

        for row in rows:
            if not isinstance(row, dict):
                continue
            rel = None
            for fkey in ("relative_path", "file_path", "file", "path"):
                rel = _normalize_serena_path(row.get(fkey), wt_resolved)
                if rel:
                    files.add(rel)
                    break
            if not rel:
                continue
            for skey in ("name_path", "caller_symbol", "symbol", "name"):
                sym = row.get(skey)
                if isinstance(sym, str) and sym.strip():
                    next_symbols.append((sym.strip(), rel))
                    break

    return files, next_symbols


def _extract_serena_files(payload: Any, worktree: Path, def_file: str) -> list[str]:
    files, _ = _extract_serena_references(payload, worktree)
    def_norm = def_file.strip().replace("\\", "/").lstrip("./") if def_file else ""
    return sorted(f for f in files if f != def_norm)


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
        """Run bounded 3-hop Serena callers BFS via a single stdio MCP session."""
        server_spec = self.server_command(ctx)
        case_ctx = PeerContext(
            binary=ctx.binary,
            root=ctx.root,
            state=ctx.state,
            project=ctx.project,
            def_file=def_file,
            language=ctx.language,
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
        deadline = time.monotonic() + timeout

        def _remaining() -> float:
            return max(0.1, deadline - time.monotonic())

        try:
            with McpStdioClient(server_spec.argv, ctx.root, env) as client:
                client.initialize(timeout=min(_remaining(), 30.0))

                # Disambiguate root definition via find_symbol + callers_mcp_after_search.
                root_call: McpCallSpec | None = None
                search_spec = self.search_mcp(case_ctx, symbol)
                try:
                    found = client.call_tool(search_spec.tool, search_spec.arguments, timeout=_remaining())
                    root_call = self.callers_mcp_after_search(case_ctx, symbol, found)
                except (ValueError, KeyError, TypeError, McpStdioError):
                    root_call = None
                if root_call is None:
                    root_call = self.callers_mcp(case_ctx, symbol)

                root_name = str(root_call.arguments.get("name_path", symbol))
                root_file = str(root_call.arguments.get("relative_path", def_file or ""))
                visited: set[tuple[str, str]] = {(root_name, root_file)}
                frontier: list[tuple[str, str]] = [(root_name, root_file)]
                files: set[str] = set()

                for hop in range(1, _SERENA_MAX_HOPS + 1):
                    next_frontier: list[tuple[str, str]] = []
                    for sym_name, sym_file in frontier:
                        if time.monotonic() >= deadline:
                            break
                        call_args: dict[str, Any] = {"name_path": sym_name}
                        if sym_file:
                            call_args["relative_path"] = sym_file
                        try:
                            raw = client.call_tool("find_referencing_symbols", call_args, timeout=_remaining())
                        except McpStdioError:
                            if hop == 1 and sym_name == root_name and sym_file == root_file:
                                raise
                            continue
                        ref_files, ref_symbols = _extract_serena_references(raw, ctx.root)
                        files.update(ref_files)
                        if hop < _SERENA_MAX_HOPS:
                            for next_name, next_file in ref_symbols:
                                key = (next_name, next_file)
                                if key not in visited:
                                    visited.add(key)
                                    next_frontier.append(key)
                    if not next_frontier or time.monotonic() >= deadline:
                        break
                    frontier = next_frontier

            wall = time.perf_counter() - t0
            def_norm = def_file.strip().replace("\\", "/").lstrip("./") if def_file else ""
            return {
                "ok": True,
                "error": None,
                "files": sorted(f for f in files if f != def_norm),
                "wall_s": wall,
            }
        except (McpStdioError, OSError) as exc:
            return {
                "ok": False,
                "error": str(exc)[-300:],
                "files": [],
                "wall_s": time.perf_counter() - t0,
            }


PLUGIN = SerenaPlugin()
