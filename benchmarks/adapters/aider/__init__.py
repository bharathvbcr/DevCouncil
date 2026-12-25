"""Aider repo-map peer adapter plugin (`--show-repo-map`; callers unsupported)."""
from __future__ import annotations

from pathlib import Path
import re
from typing import Any, Callable

from ..base import (
    CommandSpec,
    HelpProbe,
    PeerAdapterPlugin,
    PeerCapabilities,
    PeerContext,
    PreflightSpec,
)

_AIDER_FILE_RE = re.compile(r"^([^\s:][^:\n]*\.(?:py|go|rs|ts|tsx|js|jsx|c|cc|cpp|h|hpp|java|rb|swift)):$")
_AIDER_DEF_RE = re.compile(
    r"(?:^|[│|]\s*)(?:pub\s+)?(?:async\s+)?(?:def|func|fn|function|class|struct|trait|interface|enum)\s+([A-Za-z_][A-Za-z0-9_]*)"
)


def parse_aider_repo_map(text: str) -> set[tuple[str, str]]:
    """Parse `aider --show-repo-map` text output into `(file_path, symbol_name)` pairs."""
    rows: set[tuple[str, str]] = set()
    current_file: str | None = None
    for raw_line in text.splitlines():
        line = raw_line.rstrip()
        m_file = _AIDER_FILE_RE.match(line.strip())
        if m_file:
            current_file = m_file.group(1).lstrip("./")
            continue
        if current_file is None:
            continue
        m_def = _AIDER_DEF_RE.search(line)
        if m_def:
            rows.add((current_file, m_def.group(1)))
    return rows


class AiderPlugin(PeerAdapterPlugin):
    name = "aider"
    accuracy_name = "aider-repo-map"
    arm = "peer_aider_repo_map"
    label = "Aider repo-map"
    peer_group = "code_intelligence"
    default_binary = "aider"
    aliases = ("aider",)
    version_args = ("--version",)

    def capabilities(self) -> PeerCapabilities:
        return PeerCapabilities(
            cli_search=True,
            cli_callers=False,
            mcp_server=False,
            incremental_edit=False,
            daemon_mode=False,
        )

    def env_overrides(self, state: Path) -> dict[str, str]:
        return {"AIDER_CACHE_DIR": str(state / "aider")}

    def preflight_spec(self, ctx: PeerContext | None = None) -> PreflightSpec:
        return PreflightSpec(
            version_args=("--version",),
            help_probes=(
                HelpProbe(("--help",), ("--show-repo-map",), "show-repo-map flag"),
            ),
        )

    def build_command(self, ctx: PeerContext, *, cold: bool = False) -> CommandSpec | None:
        return None

    def search_command(self, ctx: PeerContext, query: str) -> CommandSpec:
        # Upstream Aider exposes `--show-repo-map` only (no --repo-map/--root/--query/--json).
        return CommandSpec(
            argv=[
                ctx.binary,
                "--show-repo-map",
                "--no-auto-commits",
                "--no-check-update",
                # Without a model and key Aider opens an onboarding prompt and hangs.
                # --show-repo-map makes no model request, so the endpoint is never used.
                "--model", "openai/local", "--openai-api-key", "local",
                "--openai-api-base", "http://127.0.0.1:9/v1",
                "--no-show-model-warnings", "--no-analytics", "--yes-always", "--no-gitignore",
                "--chat-history-file", str(ctx.state / "aider-chat.md"),
                "--input-history-file", str(ctx.state / "aider-input.txt"),
            ],
            cwd=ctx.root,
        )

    def callers_command(self, ctx: PeerContext, symbol: str) -> CommandSpec | None:
        # Aider repo-map does not expose caller/impact queries.
        return None

    def execute_blast_callers(
        self,
        ctx: PeerContext,
        symbol: str,
        def_file: str,
        run_subprocess: Callable[[list[str], Path, dict[str, str], float], Any],
        *,
        timeout: float = 120.0,
    ) -> dict[str, Any]:
        return {
            "ok": False,
            "supported": False,
            "error": "aider-repo-map does not support callers/impact queries",
            "files": [],
            "wall_s": 0.0,
        }


PLUGIN = AiderPlugin()
