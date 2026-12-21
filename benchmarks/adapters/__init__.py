"""Auto-discovered peer adapter plugin registry shared by benchmark harnesses."""
from __future__ import annotations

import importlib
from pathlib import Path
from typing import Any

from .base import (
    CALLERS_LIMIT,
    CommandSpec,
    HelpProbe,
    McpCallSpec,
    PeerAdapterPlugin,
    PeerCapabilities,
    PeerContext,
    PreflightResult,
    PreflightSpec,
    detect_repo_language,
)
from .mcp_stdio import McpStdioClient, McpStdioError, unwrap_mcp_result
from .preflight import run_preflight, run_preflight_suite


# Canonical ordering for deterministic iteration across harnesses.
_PREFERRED_ORDER: tuple[str, ...] = (
    "devmap",
    "codegraph",
    "cbm",
    "gitnexus",
    "graphify",
    "gortex",
    "serena",
    "aider",
    "scip",
    "codeql",
    "semgrep",
)

_PLUGIN_CACHE: dict[str, PeerAdapterPlugin] | None = None


def discover_plugins(*, refresh: bool = False) -> dict[str, PeerAdapterPlugin]:
    """Auto-discover all peer plugins under `benchmarks/adapters/<peer>/`."""
    global _PLUGIN_CACHE
    if _PLUGIN_CACHE is not None and not refresh:
        return dict(_PLUGIN_CACHE)

    adapters_dir = Path(__file__).resolve().parent
    discovered: dict[str, PeerAdapterPlugin] = {}
    for entry in sorted(adapters_dir.iterdir()):
        if not entry.is_dir() or entry.name.startswith("_") or entry.name == "__pycache__":
            continue
        if not (entry / "__init__.py").is_file():
            continue
        module = importlib.import_module(f"{__name__}.{entry.name}")
        plugin = getattr(module, "PLUGIN", None)
        if not isinstance(plugin, PeerAdapterPlugin):
            raise RuntimeError(f"adapter package {entry.name!r} must export PLUGIN: PeerAdapterPlugin")
        discovered[plugin.name] = plugin

    ordered: dict[str, PeerAdapterPlugin] = {}
    for key in _PREFERRED_ORDER:
        if key in discovered:
            ordered[key] = discovered.pop(key)
    for key in sorted(discovered):
        ordered[key] = discovered[key]

    _PLUGIN_CACHE = ordered
    return dict(ordered)


def all_plugins() -> list[PeerAdapterPlugin]:
    return list(discover_plugins().values())


def competition_registry() -> dict[str, PeerAdapterPlugin]:
    """Return all plugins keyed by competition_bench.py short name (includes devmap)."""
    return discover_plugins()


def accuracy_registry() -> dict[str, PeerAdapterPlugin]:
    """Return competitor peer plugins keyed by run_accuracy.py canonical name (excludes devmap)."""
    return {
        plugin.accuracy_name: plugin
        for plugin in discover_plugins().values()
        if plugin.peer_group != "internal"
    }


def accuracy_aliases() -> dict[str, str]:
    """Return alias -> accuracy_name lookup for all competitor peer plugins."""
    aliases: dict[str, str] = {}
    for plugin in accuracy_registry().values():
        for alias in (plugin.accuracy_name, plugin.name, *plugin.aliases):
            aliases[alias.lower()] = plugin.accuracy_name
    return aliases


def get_plugin(name: str) -> PeerAdapterPlugin:
    """Resolve a plugin by short name, accuracy name, or alias."""
    key = name.strip().lower()
    plugins = discover_plugins()
    if key in plugins:
        return plugins[key]
    for plugin in plugins.values():
        if key == plugin.accuracy_name.lower() or key in {a.lower() for a in plugin.aliases}:
            return plugin
    valid = ", ".join(sorted(plugins))
    raise KeyError(f"unknown peer adapter plugin: {name!r} (valid: {valid})")


__all__ = [
    "CALLERS_LIMIT",
    "CommandSpec",
    "HelpProbe",
    "McpCallSpec",
    "McpStdioClient",
    "McpStdioError",
    "PeerAdapterPlugin",
    "PeerCapabilities",
    "PeerContext",
    "PreflightResult",
    "PreflightSpec",
    "all_plugins",
    "accuracy_aliases",
    "accuracy_registry",
    "competition_registry",
    "detect_repo_language",
    "discover_plugins",
    "get_plugin",
    "run_preflight",
    "run_preflight_suite",
    "unwrap_mcp_result",
]
