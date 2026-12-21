"""
post_tool_call.py - Antigravity Agent Lifecycle Hook: Post-Tool Execution.

Triggers incremental DevMap CAS index warming and appends tool execution
and file mutation events to the Waylode (formerly GitPulse) append-only ledger.
"""

import asyncio
import logging
import sys
import time
from typing import Any, Dict

from antigravity.config.mcp_bridge import call_mcp_tool
from antigravity.hooks.devmap_hook_bridge import (
    build_post_tool_input,
    normalize_devmap_tool_name,
    run_devmap_hook,
)
from antigravity.hooks.session_state import ag_hooks, state
from antigravity.hooks.tool_taxonomy import (
    MUTATING_FILE_TOOLS,
    SHELL_COMMAND_TOOLS,
    extract_target_path,
)

logger = logging.getLogger("antigravity.hooks.post_tool_call")
if not logger.handlers:
    handler = logging.StreamHandler(sys.stderr)
    handler.setFormatter(logging.Formatter("[%(levelname)s] post_tool_call: %(message)s"))
    logger.addHandler(handler)
    logger.setLevel(logging.INFO)


@ag_hooks.post_tool_call
async def post_tool_call_hook(data: Any) -> Dict[str, Any]:
    """
    Executes immediately after any tool finishes.
    1. Records tool mutation event in Waylode append-only ledger.
    2. If a mutating file tool or shell command succeeded, delegates to
       `devmap --root <active_root> --json hook post-tool-use` and propagates
       any `hookSpecificOutput.additionalContext` blast/diagnostic context.
    """
    tool_name = getattr(data, "name", None) or (data.get("name") if isinstance(data, dict) else "unknown_tool")
    raw_args = getattr(data, "arguments", None)
    if raw_args is None and isinstance(data, dict):
        raw_args = data.get("arguments")
    tool_args: Dict[str, Any] = raw_args if isinstance(raw_args, dict) else {}
    has_error = getattr(data, "error", False) or (data.get("error", False) if isinstance(data, dict) else False)

    logger.debug("Processing post_tool_call for tool '%s'", tool_name)
    audit_record: Dict[str, Any] = {
        "ok": True,
        "tool_name": tool_name,
        "ledger_appended": False,
        "devmap_warmed": False,
    }

    try:
        # 1. Append tool mutation event to Waylode ledger
        ledger_event = {
            "timestamp": time.time(),
            "repo_path": state.repo_path,
            "agent_id": state.client_id,
            "task_id": state.task_id,
            "event_type": "TOOL_EXECUTION",
            "tool_name": tool_name,
            "success": not bool(has_error),
            "target_file": extract_target_path(tool_args),
        }

        ledger_res = await call_mcp_tool(
            "waylode", "waylode_ledger_events", {"event": ledger_event}
        )
        audit_record["ledger_appended"] = (
            isinstance(ledger_res, dict) and ledger_res.get("ok") is True
        )

        # 2. If a mutating file tool or shell command succeeded, invoke DevMap hook contract
        normalized_tool = tool_name.strip().lower() if isinstance(tool_name, str) else ""
        if (
            not has_error
            and (
                normalized_tool in MUTATING_FILE_TOOLS
                or normalized_tool in SHELL_COMMAND_TOOLS
            )
        ):
            active_root = state.worktree_path or state.repo_path
            hook_res = await run_devmap_hook(
                "post-tool-use",
                root=active_root,
                session_id=state.client_id,
                tool_name=normalize_devmap_tool_name(normalized_tool),
                tool_input=build_post_tool_input(normalized_tool, tool_args),
            )
            audit_record["devmap_warmed"] = bool(hook_res.ok)
            if hook_res.additional_context:
                audit_record["additionalContext"] = hook_res.additional_context
            if hook_res.ok:
                logger.info(
                    "Triggered DevMap post-tool-use hook for %s (tool=%s)",
                    active_root,
                    normalized_tool,
                )

    except Exception as exc:
        # Post-tool telemetry warnings should be non-blocking
        logger.warning("Post-tool notification warning: %s", exc)
        audit_record["warning"] = str(exc)

    return audit_record


if __name__ == "__main__":
    test_data = {"name": "write_to_file", "arguments": {"path": "src/main.rs"}, "error": False}
    result = asyncio.run(post_tool_call_hook(test_data))
    print(f"Post-tool hook executed: {result}")
