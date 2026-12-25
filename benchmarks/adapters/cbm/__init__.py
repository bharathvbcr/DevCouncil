"""codebase-memory-mcp (CBM) peer adapter plugin with persistent CBM_CACHE_DIR."""
from __future__ import annotations

import json
from pathlib import Path
import re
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


IMPACT_EDGES = ["CALLS", "CALL_REFERENCE", "USAGE", "INHERITS", "IMPLEMENTS", "OVERRIDE", "DECORATES", "THROWS", "RAISES"]

# Files that can share a source file's name but never hold a caller.
_DATA_SUFFIXES = (".cfg", ".gitignore", ".ini", ".json", ".lock", ".md", ".rst", ".toml", ".txt", ".yaml", ".yml")


def file_for_qualified_prefix(prefix: str, files: list[str]) -> str:
    """Map `<project>.<dir>.<module>[.<Class>...]` to the one source file it names."""
    dotted: dict[str, set[str]] = {}
    for path in files:
        stem = path.rsplit(".", 1)[0] if "." in path.rsplit("/", 1)[-1] else path
        dotted.setdefault(stem.replace("/", "."), set()).add(path)
        if stem.endswith("/__init__"):
            dotted.setdefault(stem[: -len("/__init__")].replace("/", "."), set()).add(path)
    parts = prefix.split(".")[1:]
    for end in range(len(parts), 0, -1):
        found = dotted.get(".".join(parts[:end]))
        if found:
            if len(found) > 1:
                raise ValueError(f"CBM qualified name {prefix!r} matches several files: {sorted(found)}")
            return next(iter(found))
    raise ValueError(f"CBM qualified name {prefix!r} matches no source file")


def _go_file(parts: list[str], name: str, files: list[str], root: Path) -> str | None:
    """CBM names a Go function after its package directory, plus the receiver type of a
    method: find the one file there that declares it."""
    for end in range(len(parts), -1, -1):
        folder, receiver = "/".join(parts[:end]), parts[end:]
        inside = [p for p in files if p.endswith(".go") and p.rpartition("/")[0] == folder]
        if not inside or len(receiver) > 1:
            continue
        owner = rf"\([^)]*\b{re.escape(receiver[0])}\b[^)]*\)\s*" if receiver else r"(?:\([^)]*\)\s*)?"
        declares = re.compile(rf"^func\s+{owner}{re.escape(name)}\s*[\[(]", re.MULTILINE)
        found = [p for p in inside if declares.search((root / p).read_text(encoding="utf-8", errors="replace"))]
        if len(found) > 1:
            raise ValueError(f"CBM function {name!r} is declared in several files: {sorted(found)}")
        if found:
            return found[0]
    return None


def _defining_c_file(prefix: str, name: str, files: list[str], root: Path | None) -> str | None:
    """`lib/a.c` and `lib/a.h` share one CBM name: the function is in the one with its body."""
    stem = prefix.partition(".")[2].replace(".", "/")
    pair = [p for p in files if p.rpartition(".")[0].replace(".", "/") == stem and p.endswith((".c", ".h"))]
    if root is None or len(pair) != 2:
        return None
    body = re.compile(rf"\b{re.escape(name)}\s*\([^;{{}}]*\)\s*\{{")
    found = [p for p in pair if body.search((root / p).read_text(encoding="utf-8", errors="replace"))]
    return found[0] if len(found) == 1 else None


def _file_node(prefix: str, files: list[str]) -> str:
    """The file whose own node CBM calls `<project>.<dir>.<name>.<ext>.__file__`."""
    dotted = prefix.partition(".")[2]
    found = [p for p in files if p.replace("/", ".") == dotted]
    if len(found) != 1:
        raise ValueError(f"CBM file node {prefix!r} matches {len(found)} files")
    return found[0]


def locate_caller(prefix: str, name: str, files: list[str], root: Path | None) -> tuple[str, bool]:
    """The source file of a CBM row, and whether the row is the module itself."""
    files = [p for p in files if not p.endswith(_DATA_SUFFIXES)]
    dotted = ".".join([*prefix.split(".")[1:], name])
    modules = [p for p in files if "." in p.rpartition("/")[2] and p.rpartition(".")[0].replace("/", ".") == dotted]
    if len(modules) == 1 and not modules[0].endswith(".go"):
        return modules[0], True
    if root is not None:
        found = _go_file(prefix.split(".")[1:], name, files, root)
        if found is not None:
            return found, False
    return _defining_c_file(prefix, name, files, root) or file_for_qualified_prefix(prefix, files), False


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
            daemon_mode=True,
        )

    def env_overrides(self, state: Path) -> dict[str, str]:
        # The daemon is one per runtime directory and serves one cache; a shared one
        # refuses every other repository measured at the same time.
        runtime = state / "run"
        runtime.mkdir(mode=0o700, parents=True, exist_ok=True)
        return {"CBM_CACHE_DIR": str(state / "cbm"), "CBM_RUNTIME_DIR": str(runtime)}

    def preflight_spec(self, ctx: PeerContext | None = None) -> PreflightSpec:
        return PreflightSpec(
            version_args=("--version",),
            help_probes=(
                HelpProbe(("--help",), ("cli",), "cli subcommand"),
                HelpProbe(("cli", "--help"), ("index_repository", "search_graph", "trace_path"), "cli operations"),
                HelpProbe(("cli", "index_repository", "--help"), ("--repo-path", "--name", "--persistence"), "index_repository flags"),
            ),
            required_mcp_tools=("search_graph", "trace_path"),
        )

    def start_commands(self, ctx: PeerContext) -> list[CommandSpec]:
        # Documented as the way to skip per-command start-up for CLI calls.
        return [CommandSpec(argv=[ctx.binary, "daemon", "start"], cwd=ctx.root)]

    def stop_commands(self, ctx: PeerContext) -> list[CommandSpec]:
        return [CommandSpec(argv=[ctx.binary, "daemon", "stop"], cwd=ctx.root)]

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
                ctx.binary, "cli", "trace_path",
                "--project", ctx.project,
                "--function-name", symbol,
                "--direction", "inbound",
                "--depth", str(max(1, int(depth))),
                # Calls alone by default. A change also reaches whatever refers to the
                # symbol, which is what the other tools' impact commands walk.
                "--edge-types", json.dumps(IMPACT_EDGES),
                # Test callers are omitted by default; the truth includes them.
                "--include-tests", "true",
                "--limit", str(CALLERS_LIMIT),
                "--max-output-tokens", "100000",
                "--format", "json",
            ],
            cwd=ctx.root,
        )

    def impact_candidates(self, payload: Any, symbol: str) -> list[tuple[str, str]]:
        rows = payload["suggestions"] if payload.get("status") == "ambiguous" else []
        return [(row["file_path"], row["qualified_name"]) for row in rows]

    def impact_files(self, payload: Any, source_files: list[str], root: Path) -> set[str]:
        callers = payload["callers"]
        name = callers["cols"].index("name")
        return {
            group.get("file") or (
                _file_node(group["qn_prefix"], source_files) if row[name] == "__file__"
                else locate_caller(group["qn_prefix"], row[name], source_files, root)[0])
            for group in callers["groups"] for row in group["rows"]
        }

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
            "trace_path",
            {
                "project": ctx.project,
                "function_name": symbol,
                "direction": "inbound",
                "depth": 1,
                "include_tests": True,
                "limit": CALLERS_LIMIT,
                "max_output_tokens": 100000,
                "format": "json",
            },
        )


PLUGIN = CbmPlugin()
