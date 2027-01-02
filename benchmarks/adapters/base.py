"""Base plugin contract for DevMap competition and accuracy peer adapters."""
from __future__ import annotations

from abc import ABC, abstractmethod
from dataclasses import dataclass, field
import inspect
from pathlib import Path
from typing import Any, Callable


CALLERS_LIMIT = 1000


@dataclass(frozen=True)
class PeerCapabilities:
    """Explicit transport and workflow capabilities for a registered peer."""

    cli_search: bool = False
    cli_callers: bool = False
    mcp_server: bool = False
    incremental_edit: bool = False
    daemon_mode: bool = False

    def to_dict(self) -> dict[str, bool]:
        return {
            "cli_search": self.cli_search,
            "cli_callers": self.cli_callers,
            "mcp_server": self.mcp_server,
            "incremental_edit": self.incremental_edit,
            "daemon_mode": self.daemon_mode,
        }


@dataclass
class PeerContext:
    """Execution context passed to peer plugin methods."""

    binary: str
    root: Path
    state: Path
    project: str
    db: Path | None = None
    language: str | None = None
    def_file: str | None = None
    def_line: int | None = None
    cbm_persistence: bool = True

    def __post_init__(self) -> None:
        if self.db is None:
            self.db = self.state / "devmap.sqlite"


@dataclass(frozen=True)
class CommandSpec:
    """Direct peer command invocation (no Python wrapper process)."""

    argv: list[str]
    cwd: Path | None = None
    env_overrides: dict[str, str] = field(default_factory=dict)


@dataclass(frozen=True)
class McpCallSpec:
    """Direct MCP JSON-RPC tools/call specification."""

    tool: str
    arguments: dict[str, Any]


@dataclass(frozen=True)
class HelpProbe:
    """One `--help` probe asserting required subcommands/flags exist."""

    args: tuple[str, ...]
    required_tokens: tuple[str, ...]
    description: str = ""


@dataclass(frozen=True)
class PreflightSpec:
    """Declarative preflight requirements for a peer binary."""

    version_args: tuple[str, ...] = ("--version",)
    help_probes: tuple[HelpProbe, ...] = ()
    required_mcp_tools: tuple[str, ...] = ()


@dataclass
class PreflightResult:
    """Structured result of probing a single peer binary."""

    peer: str
    binary: str
    ok: bool
    version: str
    checks: list[dict[str, Any]] = field(default_factory=list)
    errors: list[str] = field(default_factory=list)

    def to_dict(self) -> dict[str, Any]:
        return {
            "peer": self.peer,
            "binary": self.binary,
            "ok": self.ok,
            "version": self.version,
            "checks": self.checks,
            "errors": self.errors,
        }


def detect_repo_language(root: Path, explicit: str | None = None, def_file: str | None = None) -> str:
    """Infer primary repository language from explicit hint, def_file, or repo files."""
    if explicit:
        norm = explicit.strip().lower()
        alias_map = {
            "py": "python",
            "python3": "python",
            "golang": "go",
            "rs": "rust",
            "ts": "typescript",
            "tsx": "typescript",
            "js": "javascript",
            "jsx": "javascript",
            "c++": "cpp",
            "rb": "ruby",
        }
        return alias_map.get(norm, norm)

    ext_map = {
        ".py": "python",
        ".go": "go",
        ".rs": "rust",
        ".ts": "typescript",
        ".tsx": "typescript",
        ".js": "javascript",
        ".jsx": "javascript",
        ".java": "java",
        ".c": "c",
        ".cc": "cpp",
        ".cpp": "cpp",
        ".rb": "ruby",
        ".swift": "swift",
    }
    if def_file:
        ext = Path(def_file).suffix.lower()
        if ext in ext_map:
            return ext_map[ext]

    counts: dict[str, int] = {}
    if root.is_dir():
        try:
            for entry in root.rglob("*"):
                if entry.is_file() and ".git" not in entry.parts:
                    lang = ext_map.get(entry.suffix.lower())
                    if lang:
                        counts[lang] = counts.get(lang, 0) + 1
        except OSError:
            pass
    if counts:
        return max(sorted(counts), key=lambda k: counts[k])
    return "python"


class PeerAdapterPlugin(ABC):
    """Uniform plugin interface shared by competition_bench.py and run_accuracy.py."""

    name: str
    accuracy_name: str
    arm: str
    label: str
    peer_group: str
    default_binary: str
    aliases: tuple[str, ...] = ()
    version_args: tuple[str, ...] = ("--version",)

    @abstractmethod
    def capabilities(self) -> PeerCapabilities:
        """Return explicit transport and workflow capabilities."""

    def env_overrides(self, state: Path) -> dict[str, str]:
        """Return isolated environment variables for this peer."""
        return {}

    def preflight_spec(self, ctx: PeerContext | None = None) -> PreflightSpec:
        """Return declarative preflight probes for this peer."""
        return PreflightSpec(version_args=self.version_args)

    def preflight(
        self,
        binary: str | Path,
        *,
        cwd: Path | None = None,
        state_dir: Path | None = None,
        language: str | None = None,
        timeout: float = 15.0,
    ) -> PreflightResult:
        """Probe the live binary against this plugin's preflight specification."""
        from .preflight import run_preflight

        return run_preflight(
            self,
            binary,
            cwd=cwd,
            state_dir=state_dir,
            language=language,
            timeout=timeout,
        )

    def start_commands(self, ctx: PeerContext) -> list[CommandSpec]:
        """Commands that bring up a resident daemon the peer documents for CLI use.

        Run untimed before the first build; the harness records their cost separately.
        """
        return []

    def ready_command(self, ctx: PeerContext) -> CommandSpec | None:
        """Command that exits 0 once a daemon started by start_commands accepts work."""
        return None

    def stop_commands(self, ctx: PeerContext) -> list[CommandSpec]:
        """Commands that shut down whatever start_commands brought up."""
        return []

    def callers_requalified(self, ctx: PeerContext, symbol: str, payload: Any) -> str | None:
        """What to ask for instead when the peer answered that `symbol` is ambiguous:
        its own identifier for the definition in `ctx.def_file`. None means give up."""
        return None

    def callers_mcp_after_search(self, ctx: PeerContext, symbol: str, found: Any) -> McpCallSpec | None:
        """For a peer whose callers tool needs the definition's location: build that
        call from the peer's own search answer. None means callers_mcp suffices."""
        return None

    def build_command(self, ctx: PeerContext, *, cold: bool = False) -> CommandSpec | None:
        """Return the direct CLI build/index command, or None if no build step is needed."""
        return None

    def search_command(
        self, ctx: PeerContext, query: str, path_prefix: str | None = None
    ) -> CommandSpec | None:
        """Return the direct CLI search command, or None if unsupported or multi-step."""
        return None

    def callers_command(self, ctx: PeerContext, symbol: str) -> CommandSpec | None:
        """Return the direct CLI callers command, or None if unsupported or multi-step."""
        return None

    def impact_command(
        self, ctx: PeerContext, symbol: str, *, depth: int = 3
    ) -> CommandSpec | None:
        """Return the transitive blast-radius/impact CLI command (defaults to callers_command)."""
        return self.callers_command(ctx, symbol)

    def impact_files(self, payload: Any, source_files: list[str], root: Path) -> set[str] | None:
        """Repository-relative files named by this peer's impact_command JSON.

        None means the generic path collector is right for this peer. A payload whose
        shape is not recognized must raise: zero files is a real, scoreable answer.
        """
        return None

    def impact_candidates(self, payload: Any, symbol: str) -> list[tuple[str, str]]:
        """(file, identifier) of every definition of `symbol` an answer without impact
        rows offers. impact_command must accept the identifier as its symbol."""
        return []

    def server_command(self, ctx: PeerContext) -> CommandSpec | None:
        """Return the stdio MCP server command, or None if mcp_server=False."""
        return None

    def search_mcp(self, ctx: PeerContext, query: str) -> McpCallSpec | None:
        """Return the MCP tools/call spec for search, or None if unsupported."""
        return None

    def callers_mcp(self, ctx: PeerContext, symbol: str) -> McpCallSpec | None:
        """Return the MCP tools/call spec for callers, or None if unsupported."""
        return None

    def build(self, ctx: PeerContext, *, cold: bool = False) -> list[str] | None:
        """Convenience returning build argv (for direct-command callers)."""
        spec = self.build_command(ctx, cold=cold)
        return spec.argv if spec is not None else None

    def search(
        self, ctx: PeerContext, query: str, path_prefix: str | None = None
    ) -> list[str] | None:
        """Convenience returning search argv (for direct-command callers)."""
        if path_prefix is not None:
            params = inspect.signature(self.search_command).parameters
            accepts_prefix = "path_prefix" in params or any(
                p.kind == inspect.Parameter.VAR_KEYWORD for p in params.values()
            )
            spec = (
                self.search_command(ctx, query, path_prefix=path_prefix)
                if accepts_prefix
                else self.search_command(ctx, query)
            )
        else:
            spec = self.search_command(ctx, query)
        return spec.argv if spec is not None else None

    def callers(self, ctx: PeerContext, symbol: str) -> list[str] | None:
        """Convenience returning callers argv (for direct-command callers)."""
        spec = self.callers_command(ctx, symbol)
        return spec.argv if spec is not None else None

    def impact(
        self, ctx: PeerContext, symbol: str, *, depth: int = 3
    ) -> list[str] | None:
        """Convenience returning transitive blast-radius/impact argv."""
        spec = self.impact_command(ctx, symbol, depth=depth)
        return spec.argv if spec is not None else None

    def server(self, ctx: PeerContext) -> list[str] | None:
        """Convenience returning MCP server argv."""
        spec = self.server_command(ctx)
        return spec.argv if spec is not None else None

    def has_custom_callers_pipeline(self) -> bool:
        """True if callers requires a multi-step pipeline (e.g. CodeQL .ql + bqrs decode, SCIP decode)."""
        return False

    def has_custom_search_pipeline(self) -> bool:
        """True if search requires a multi-step pipeline (e.g. CodeQL .ql + bqrs decode, SCIP decode)."""
        return False

    def execute_search_pipeline(
        self,
        ctx: PeerContext,
        query: str,
        run_step: Callable[[str, list[str], Path, dict[str, str]], dict[str, Any]],
        env: dict[str, str],
    ) -> dict[str, Any]:
        """Execute a multi-step search pipeline using the harness's timed runner."""
        raise NotImplementedError(f"{self.name} does not implement a custom search pipeline")

    def execute_callers_pipeline(
        self,
        ctx: PeerContext,
        symbol: str,
        run_step: Callable[[str, list[str], Path, dict[str, str]], dict[str, Any]],
        env: dict[str, str],
    ) -> dict[str, Any]:
        """Execute a multi-step callers pipeline using the harness's timed runner."""
        raise NotImplementedError(f"{self.name} does not implement a custom callers pipeline")

    def execute_blast_callers(
        self,
        ctx: PeerContext,
        symbol: str,
        def_file: str,
        run_subprocess: Callable[[list[str], Path, dict[str, str], float], Any],
        *,
        timeout: float = 120.0,
    ) -> dict[str, Any] | None:
        """Optional custom execution for run_accuracy.py blast-radius queries.

        Returns None to use the default direct CLI callers_command execution,
        or a result dict `{ok, error, files, wall_s, ...}`.
        """
        return None
