"""
devmap_hook_bridge.py - Asynchronous bridge to the host-neutral `devmap hook` CLI contract.

Invokes `devmap --root <active_root> --json hook <event>` with normalized JSON stdin,
enforces strict latency budgets aligned with `rust/devmap-cli/src/hook.rs`, parses
optional JSON stdout (including `hookSpecificOutput.additionalContext`), and fails
non-blockingly on missing binaries, timeouts, or non-zero exit codes.
"""

import asyncio
from dataclasses import dataclass
import json
import logging
import os
import sys
from typing import Any, Dict, Mapping, Optional

from antigravity.config.mcp_bridge import _resolve_binary_command
from antigravity.hooks.tool_taxonomy import (
    DEVMAP_SHELL_TOOL_NAMES,
    MUTATING_FILE_TOOLS,
    SHELL_COMMAND_TOOLS,
    extract_shell_command,
    extract_target_path,
)

logger = logging.getLogger("antigravity.hooks.devmap_hook_bridge")
if not logger.handlers:
    handler = logging.StreamHandler(sys.stderr)
    handler.setFormatter(logging.Formatter("[%(levelname)s] devmap_hook_bridge: %(message)s"))
    logger.addHandler(handler)
    logger.setLevel(logging.INFO)

# Bounded timeouts aligned with `rust/devmap-cli/src/hook.rs` budgets
# (`DETACH_BUDGET` = 100ms, `POST_TOOL_BLAST_BUDGET` = 400ms, `SESSION_START_BUDGET` = 10s)
# plus process spawn overhead.
POST_TOOL_USE_TIMEOUT_S = 1.0
SESSION_END_TIMEOUT_S = 1.0
SESSION_START_TIMEOUT_S = 10.5
DEFAULT_HOOK_TIMEOUT_S = 1.5

_EVENT_TIMEOUTS_S: Dict[str, float] = {
    "post-tool-use": POST_TOOL_USE_TIMEOUT_S,
    "session-end": SESSION_END_TIMEOUT_S,
    "session-start": SESSION_START_TIMEOUT_S,
}


@dataclass(frozen=True)
class DevMapHookResult:
    """Structured outcome of a `devmap --root <root> --json hook <event>` call."""

    ok: bool
    exit_code: Optional[int] = None
    stdout_json: Optional[Dict[str, Any]] = None
    additional_context: Optional[str] = None
    stderr: str = ""
    error: Optional[str] = None


def resolve_devmap_binary() -> Optional[str]:
    """Resolves the `devmap` executable via `mcp_bridge._resolve_binary_command`."""
    cmd = _resolve_binary_command("devmap")
    if cmd and cmd[0]:
        return cmd[0]
    return None


def _timeout_for_event(event: str, override: Optional[float] = None) -> float:
    if override is not None and override > 0:
        return override
    raw = os.environ.get("ANTIGRAVITY_DEVMAP_HOOK_TIMEOUT_S", "").strip()
    if raw:
        try:
            val = float(raw)
            if val > 0:
                return val
        except ValueError:
            pass
    return _EVENT_TIMEOUTS_S.get(event, DEFAULT_HOOK_TIMEOUT_S)


def normalize_devmap_tool_name(tool_name: str) -> str:
    """
    Normalizes an Antigravity tool name for `devmap hook post-tool-use`.

    Shell tool aliases not in DevMap's `SHELL_TOOLS` (`bash`, `shell`,
    `run_terminal_cmd`, `terminal`) are normalized to `"shell"` so
    `rust/devmap-cli/src/hook.rs` applies its read-only command filter and
    2-second shell coalescing window.
    """
    normalized = tool_name.strip().lower()
    if normalized in SHELL_COMMAND_TOOLS and normalized not in DEVMAP_SHELL_TOOL_NAMES:
        return "shell"
    return normalized


def build_post_tool_input(
    tool_name: str, raw_args: Optional[Mapping[str, Any]]
) -> Dict[str, Any]:
    """
    Builds the normalized `tool_input` object for `devmap hook post-tool-use`.

    - Preserves original tool arguments (such as `old_string`, `new_string`, `edits`).
    - Populates `file_path` for mutating file tools via `extract_target_path`.
    - Populates `command` unchanged for shell tools via `extract_shell_command`.
    """
    tool_input: Dict[str, Any] = dict(raw_args) if isinstance(raw_args, Mapping) else {}
    normalized = tool_name.strip().lower()

    if normalized in MUTATING_FILE_TOOLS:
        target_path = extract_target_path(raw_args)
        if target_path and "file_path" not in tool_input:
            tool_input["file_path"] = target_path

    if normalized in SHELL_COMMAND_TOOLS:
        command = extract_shell_command(raw_args)
        if command is not None:
            tool_input["command"] = command

    return tool_input


def _extract_additional_context(stdout_json: Optional[Dict[str, Any]]) -> Optional[str]:
    if not isinstance(stdout_json, dict):
        return None
    hook_output = stdout_json.get("hookSpecificOutput")
    if isinstance(hook_output, dict):
        ctx = hook_output.get("additionalContext")
        if isinstance(ctx, str) and ctx.strip():
            return ctx
    return None


async def run_devmap_hook(
    event: str,
    *,
    root: str,
    session_id: Optional[str] = None,
    tool_name: Optional[str] = None,
    tool_input: Optional[Dict[str, Any]] = None,
    timeout_s: Optional[float] = None,
) -> DevMapHookResult:
    """
    Executes `devmap --root <root> --json hook <event>` asynchronously.

    Always non-blocking: returns `DevMapHookResult(ok=False, ...)` and logs a
    warning if `devmap` is unavailable, times out, or exits non-zero.
    """
    binary = resolve_devmap_binary()
    if not binary:
        msg = f"devmap binary not found; skipping devmap hook {event}"
        logger.warning("%s", msg)
        return DevMapHookResult(ok=False, error=msg)

    active_root = root or os.getcwd()
    payload: Dict[str, Any] = {"cwd": active_root}
    if session_id:
        payload["session_id"] = session_id
    if tool_name is not None:
        payload["tool_name"] = tool_name
    if tool_input is not None:
        payload["tool_input"] = tool_input

    stdin_bytes = json.dumps(payload, default=str).encode("utf-8")
    budget_s = _timeout_for_event(event, override=timeout_s)
    cmd = [binary, "--root", active_root, "--json", "hook", event]

    proc: Optional[asyncio.subprocess.Process] = None
    try:
        proc = await asyncio.create_subprocess_exec(
            *cmd,
            stdin=asyncio.subprocess.PIPE,
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.PIPE,
        )
        stdout_bytes, stderr_bytes = await asyncio.wait_for(
            proc.communicate(input=stdin_bytes),
            timeout=budget_s,
        )
    except asyncio.TimeoutError:
        if proc is not None and proc.returncode is None:
            try:
                proc.kill()
                await proc.wait()
            except ProcessLookupError:
                pass
        msg = f"devmap hook {event} timed out after {budget_s:.2f}s"
        logger.warning("%s", msg)
        return DevMapHookResult(ok=False, error=msg)
    except Exception as exc:
        msg = f"devmap hook {event} execution failed: {exc}"
        logger.warning("%s", msg)
        return DevMapHookResult(ok=False, error=msg)

    stderr_text = stderr_bytes.decode("utf-8", errors="replace").strip()
    stdout_text = stdout_bytes.decode("utf-8", errors="replace").strip()

    stdout_json: Optional[Dict[str, Any]] = None
    if stdout_text:
        try:
            parsed = json.loads(stdout_text)
            if isinstance(parsed, dict):
                stdout_json = parsed
            else:
                logger.warning(
                    "devmap hook %s returned non-object JSON stdout (%s)",
                    event,
                    type(parsed).__name__,
                )
        except json.JSONDecodeError as exc:
            logger.warning("devmap hook %s returned invalid JSON stdout: %s", event, exc)

    additional_context = _extract_additional_context(stdout_json)
    ok = proc.returncode == 0
    error: Optional[str] = None
    if not ok:
        error = stderr_text or f"devmap hook {event} exited with code {proc.returncode}"
        logger.warning("devmap hook %s failed (exit=%s): %s", event, proc.returncode, error)

    return DevMapHookResult(
        ok=ok,
        exit_code=proc.returncode,
        stdout_json=stdout_json,
        additional_context=additional_context,
        stderr=stderr_text,
        error=error,
    )
