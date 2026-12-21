"""
tool_taxonomy.py - Canonical tool classification and argument extractors for Antigravity hooks.

Shared single source of truth used by both pre_tool_call_decide.py and post_tool_call.py
so pre-tool guards and post-tool DevMap index hooks never drift on tool coverage or
argument key names.
"""

from typing import Any, Mapping, Optional

# Canonical set of all 16 mutating file tools guarded by Antigravity hooks.
MUTATING_FILE_TOOLS: frozenset[str] = frozenset(
    {
        "edit_file",
        "replace_file_content",
        "multi_replace_file_content",
        "create_file",
        "write_to_file",
        "write_file",
        "write",
        "edit",
        "multiedit",
        "multi_edit",
        "multi_edit_file",
        "append_file",
        "delete_file",
        "patch_file",
        "notebook_edit",
        "notebookedit",
    }
)

# Canonical set of all 10 shell / terminal execution tools guarded by Antigravity hooks.
SHELL_COMMAND_TOOLS: frozenset[str] = frozenset(
    {
        "run_command",
        "bash",
        "powershell",
        "exec",
        "shell",
        "cmd",
        "run_terminal_cmd",
        "execute_command",
        "run_shell_command",
        "terminal",
    }
)

# Shell tool names recognized natively by `rust/devmap-cli/src/hook.rs` (`SHELL_TOOLS`).
DEVMAP_SHELL_TOOL_NAMES: frozenset[str] = frozenset(
    {
        "bash",
        "shell",
        "run_terminal_cmd",
        "terminal",
    }
)

# Ordered target-path argument keys for file mutation tools.
PATH_ARG_KEYS: tuple[str, ...] = (
    "TargetFile",
    "target_file",
    "path",
    "file_path",
    "AbsolutePath",
    "absolute_path",
    "FilePath",
    "filepath",
    "notebook_path",
)

# Ordered command argument keys for shell / terminal execution tools.
COMMAND_ARG_KEYS: tuple[str, ...] = (
    "CommandLine",
    "command",
    "cmd",
    "script",
    "command_line",
)


def extract_target_path(raw_args: Optional[Mapping[str, Any]]) -> Optional[str]:
    """Extracts the first non-empty target file path string from tool arguments."""
    if not isinstance(raw_args, Mapping):
        return None
    for key in PATH_ARG_KEYS:
        val = raw_args.get(key)
        if isinstance(val, str) and val.strip():
            return val.strip()
    return None


def extract_shell_command(raw_args: Optional[Mapping[str, Any]]) -> Optional[str]:
    """
    Extracts the first non-empty shell command string from tool arguments.

    Returns the command text unchanged (without rewriting or stripping) so
    downstream consumers such as `devmap hook post-tool-use` receive the exact
    shell command payload for classification and coalescing.
    """
    if not isinstance(raw_args, Mapping):
        return None
    for key in COMMAND_ARG_KEYS:
        val = raw_args.get(key)
        if isinstance(val, str) and val.strip():
            return val
    return None
