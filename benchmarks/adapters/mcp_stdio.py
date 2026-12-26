"""Bounded stdio JSON-RPC 2.0 MCP client for preflight probes and peer queries."""
from __future__ import annotations

import json
import os
from pathlib import Path
import selectors
import signal
import subprocess
import time
from typing import Any


MAX_MCP_FRAME_BYTES = 16 * 1024 * 1024


class McpStdioError(RuntimeError):
    """Raised when a stdio MCP session fails or times out."""


def _terminate_process_group(proc: subprocess.Popen[bytes]) -> None:
    try:
        os.killpg(proc.pid, signal.SIGTERM)
    except ProcessLookupError:
        return
    try:
        proc.wait(timeout=2.0)
    except subprocess.TimeoutExpired:
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        try:
            proc.wait(timeout=2.0)
        except subprocess.TimeoutExpired:
            pass


class McpStdioClient:
    """Minimal bounded stdio MCP client for `initialize`, `tools/list`, and `tools/call`."""

    def __init__(
        self,
        argv: list[str],
        cwd: Path,
        env: dict[str, str],
    ) -> None:
        self.argv = argv
        self.process = subprocess.Popen(
            argv,
            cwd=str(cwd),
            env=env,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            start_new_session=True,
        )
        assert self.process.stdout is not None
        self.selector = selectors.DefaultSelector()
        self.selector.register(self.process.stdout, selectors.EVENT_READ)
        self._buffer = b""
        self._serial = 0
        self.tools: dict[str, dict[str, Any]] = {}

    def close(self) -> None:
        try:
            if self.process.stdin and not self.process.stdin.closed:
                self.process.stdin.close()
        except OSError:
            pass
        _terminate_process_group(self.process)
        try:
            self.selector.close()
        except Exception:
            pass
        for stream in (self.process.stdout, self.process.stderr):
            try:
                if stream and not stream.closed:
                    stream.close()
            except OSError:
                pass

    def __enter__(self) -> "McpStdioClient":
        return self

    def __exit__(self, *_exc: object) -> None:
        self.close()

    def request(self, method: str, params: dict[str, Any], *, timeout: float = 15.0) -> Any:
        self._serial += 1
        req_id = self._serial
        assert self.process.stdin is not None
        assert self.process.stdout is not None
        payload = json.dumps({
            "jsonrpc": "2.0",
            "id": req_id,
            "method": method,
            "params": params,
        }) + "\n"
        try:
            self.process.stdin.write(payload.encode("utf-8"))
            self.process.stdin.flush()
        except OSError as exc:
            raise McpStdioError(f"failed writing MCP {method}: {exc}") from exc

        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            while b"\n" in self._buffer:
                line, self._buffer = self._buffer.split(b"\n", 1)
                stripped = line.strip()
                if not stripped:
                    continue
                try:
                    msg = json.loads(stripped)
                except json.JSONDecodeError as exc:
                    raise McpStdioError(f"invalid JSON-RPC frame from MCP server: {exc}") from exc
                if msg.get("id") != req_id:
                    continue
                if "error" in msg:
                    raise McpStdioError(f"MCP {method} error: {msg['error']}")
                return msg.get("result")

            remaining = max(0.0, deadline - time.monotonic())
            if not self.selector.select(min(0.05, remaining)):
                if self.process.poll() is not None:
                    stderr_tail = ""
                    if self.process.stderr:
                        try:
                            stderr_tail = self.process.stderr.read().decode("utf-8", errors="replace").strip()[-300:]
                        except OSError:
                            pass
                    raise McpStdioError(
                        f"MCP server exited ({self.process.returncode}) before replying to {method}"
                        + (f": {stderr_tail}" if stderr_tail else "")
                    )
                continue

            chunk = os.read(self.process.stdout.fileno(), 65536)
            if not chunk:
                raise McpStdioError(f"MCP stdout closed before replying to {method}")
            self._buffer += chunk
            if len(self._buffer) > MAX_MCP_FRAME_BYTES:
                raise McpStdioError("MCP response frame exceeded size limit")
        raise McpStdioError(f"MCP {method} timed out after {timeout}s")

    def initialize(self, *, timeout: float = 15.0) -> dict[str, Any]:
        init_res = self.request(
            "initialize",
            {
                "protocolVersion": "2025-11-25",
                "clientInfo": {"name": "devmap-adapter-preflight", "version": "1"},
                "capabilities": {},
            },
            timeout=timeout,
        )
        assert self.process.stdin is not None
        try:
            self.process.stdin.write(b'{"jsonrpc":"2.0","method":"notifications/initialized"}\n')
            self.process.stdin.flush()
        except OSError as exc:
            raise McpStdioError(f"failed sending notifications/initialized: {exc}") from exc
        listing = self.request("tools/list", {}, timeout=timeout)
        tools_list = (listing or {}).get("tools") if isinstance(listing, dict) else None
        if not isinstance(tools_list, list):
            raise McpStdioError("MCP tools/list response missing 'tools' list")
        self.tools = {
            t["name"]: t
            for t in tools_list
            if isinstance(t, dict) and isinstance(t.get("name"), str)
        }
        return {"initialize": init_res, "tools": listing}

    def call_tool(self, name: str, arguments: dict[str, Any], *, timeout: float = 30.0) -> Any:
        if name not in self.tools:
            raise McpStdioError(f"MCP server did not advertise tool {name!r}")
        result = self.request("tools/call", {"name": name, "arguments": arguments}, timeout=timeout)
        if isinstance(result, dict) and result.get("isError"):
            raise McpStdioError(f"MCP tool {name!r} returned error: {result}")
        return result


def _text_payload(text: str) -> Any:
    """JSON if the text is JSON, allowing GitNexus's "---" hint after it; else the raw text."""
    try:
        value, end = json.JSONDecoder().raw_decode(text)
    except json.JSONDecodeError:
        return {"native_text": text}
    rest = text[end:].strip()
    return value if not rest or rest.startswith("---") else {"native_text": text}


def unwrap_mcp_result(value: Any) -> Any:
    """Unwrap structuredContent or single text JSON payload from an MCP tools/call result."""
    if isinstance(value, dict) and "structuredContent" in value:
        inner = value["structuredContent"]
        if isinstance(inner, dict) and set(inner) == {"result"} and isinstance(inner["result"], str):
            # FastMCP wraps a tool that returns text as {"result": "<json>"}.
            return _text_payload(inner["result"])
        return inner
    if isinstance(value, dict) and isinstance(value.get("content"), list):
        texts = [
            item["text"]
            for item in value["content"]
            if isinstance(item, dict) and item.get("type") == "text" and isinstance(item.get("text"), str)
        ]
        if len(texts) == 1:
            return _text_payload(texts[0])
    return value
