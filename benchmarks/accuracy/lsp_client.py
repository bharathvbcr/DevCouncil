#!/usr/bin/env python3
"""Minimal offline JSON-RPC stdio LSP client for textDocument/references.

Supports rust-analyzer (Rust), gopls (Go), and typescript-language-server (TypeScript).
"""
from __future__ import annotations

import json
import os
from pathlib import Path
import select
import shutil
import subprocess
import time
from urllib.parse import unquote, urlparse

LANGUAGE_IDS = {
    "rust": "rust",
    "go": "go",
    "typescript": "typescript",
    "python": "python",
    "swift": "swift",
    "kotlin": "kotlin",
    "c": "c",
    "java": "java",
}


def resolve_lsp_binary(server_name: str, extra_paths: list[str] | None = None) -> str | None:
    search_dirs: list[str] = []
    if extra_paths:
        search_dirs.extend(extra_paths)
    search_dirs.extend([
        "/tmp/lsp-tools/bin",
        "/tmp/lsp-tools/node_modules/.bin",
    ])
    for d in search_dirs:
        cand = Path(d) / server_name
        if cand.is_file() and os.access(cand, os.X_OK):
            return str(cand)
    return shutil.which(server_name)


def lsp_command(server_name: str, binary: str) -> list[str]:
    if server_name == "typescript-language-server":
        tsserver = Path(binary).resolve().parent.parent / "typescript" / "lib" / "tsserver.js"
        if not tsserver.is_file():
            tsserver = Path("/tmp/lsp-tools/node_modules/typescript/lib/tsserver.js")
        if tsserver.is_file():
            return [binary, "--stdio", "--tsserver-path", str(tsserver)]
        return [binary, "--stdio"]
    if server_name == "gopls":
        return [binary, "serve"]
    if server_name == "pyright-langserver":
        return [binary, "--stdio"]
    return [binary]


def find_workspace_root(repo_root: Path, rel_file: str, language: str) -> Path:
    """Find nearest module/project root inside repo_root for better LSP resolution."""
    markers = {
        "go": ["go.mod"],
        "typescript": ["tsconfig.json", "package.json"],
        "rust": ["Cargo.toml"],
        "python": ["pyproject.toml", "setup.cfg", "setup.py"],
        "swift": ["Package.swift"],
        "kotlin": ["settings.gradle.kts", "settings.gradle", "build.gradle.kts", "pom.xml"],
        "c": ["compile_commands.json", "CMakeLists.txt", "Makefile"],
        "java": ["pom.xml", "build.gradle", "build.gradle.kts"],
    }.get(language, [])
    if not markers:
        return repo_root
    cur = (repo_root / rel_file).resolve().parent
    repo_res = repo_root.resolve()
    if language == "rust":
        # Prefer top-level Cargo workspace root if present
        if (repo_res / "Cargo.toml").is_file():
            return repo_res
    while True:
        for m in markers:
            if (cur / m).is_file():
                return cur
        if cur == repo_res or repo_res not in cur.parents:
            break
        cur = cur.parent
    return repo_root


def uri_to_relpath(uri: str, root: Path) -> str | None:
    parsed = urlparse(uri)
    if parsed.scheme != "file":
        return None
    fpath = Path(unquote(parsed.path)).resolve()
    root_res = root.resolve()
    try:
        return fpath.relative_to(root_res).as_posix()
    except ValueError:
        return None


def _send_msg(proc: subprocess.Popen[bytes], payload: dict) -> None:
    body = json.dumps(payload).encode("utf-8")
    header = f"Content-Length: {len(body)}\r\n\r\n".encode("ascii")
    assert proc.stdin is not None
    proc.stdin.write(header + body)
    proc.stdin.flush()


def _read_msg(proc: subprocess.Popen[bytes], deadline: float) -> dict | None:
    assert proc.stdout is not None
    fd = proc.stdout.fileno()
    buf = b""
    content_length: int | None = None
    while time.monotonic() < deadline:
        remaining = max(0.05, deadline - time.monotonic())
        ready, _, _ = select.select([fd], [], [], min(remaining, 0.5))
        if not ready:
            if proc.poll() is not None:
                return None
            continue
        chunk = os.read(fd, 1)
        if not chunk:
            return None
        buf += chunk
        if buf.endswith(b"\r\n\r\n"):
            for line in buf.decode("ascii", errors="ignore").splitlines():
                if line.lower().startswith("content-length:"):
                    content_length = int(line.split(":", 1)[1].strip())
            break
    if content_length is None:
        return None
    body = b""
    while len(body) < content_length and time.monotonic() < deadline:
        remaining = max(0.05, deadline - time.monotonic())
        ready, _, _ = select.select([fd], [], [], min(remaining, 0.5))
        if not ready:
            if proc.poll() is not None:
                return None
            continue
        chunk = os.read(fd, content_length - len(body))
        if not chunk:
            return None
        body += chunk
    if len(body) < content_length:
        return None
    try:
        return json.loads(body.decode("utf-8", errors="replace"))
    except json.JSONDecodeError:
        return None


def _wait_for_response(proc: subprocess.Popen[bytes], req_id: int, deadline: float) -> dict | None:
    while time.monotonic() < deadline:
        msg = _read_msg(proc, deadline)
        if msg is None:
            return None
        if msg.get("id") == req_id and ("result" in msg or "error" in msg):
            return msg
        # Respond to server-initiated requests (e.g. client/registerCapability)
        if "id" in msg and "method" in msg:
            try:
                _send_msg(proc, {"jsonrpc": "2.0", "id": msg["id"], "result": None})
            except OSError:
                return None
    return None


def query_lsp_references(
    root: Path,
    rel_file: str,
    line_1based: int,
    col_0based: int,
    language: str,
    server_name: str,
    binary: str,
    timeout_s: float = 15.0,
) -> dict:
    """Query textDocument/references for a symbol at (rel_file, line_1based, col_0based).

    Returns {"ok": bool, "files": list[str], "locations": int, "error": str | None, "wall_s": float}.
    """
    t0 = time.perf_counter()
    abs_file = (root / rel_file).resolve()
    if not abs_file.is_file():
        return {"ok": False, "files": [], "locations": 0, "error": "file_not_found", "wall_s": 0.0}

    cmd = lsp_command(server_name, binary)
    ws_root = find_workspace_root(root, rel_file, language)
    extra_path = "/tmp/lsp-tools/bin:/tmp/lsp-tools/node_modules/.bin"
    env = {
        **os.environ,
        "PATH": f"{extra_path}{os.pathsep}{os.environ.get('PATH', '')}",
        "GIT_TERMINAL_PROMPT": "0",
        "GOPROXY": "off",
        "CARGO_NET_OFFLINE": "true",
        "NO_PROXY": "*",
    }
    proc = subprocess.Popen(
        cmd,
        cwd=str(ws_root),
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        env=env,
    )
    deadline = time.monotonic() + timeout_s
    try:
        root_uri = ws_root.resolve().as_uri()
        file_uri = abs_file.as_uri()
        _send_msg(proc, {
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "processId": os.getpid(),
                "rootUri": root_uri,
                "workspaceFolders": [{"uri": root_uri, "name": ws_root.name}],
                "capabilities": {
                    "textDocument": {
                        "references": {"dynamicRegistration": False},
                    }
                },
            },
        })
        init_resp = _wait_for_response(proc, 1, deadline)
        if init_resp is None:
            return {
                "ok": False,
                "files": [],
                "locations": 0,
                "error": "initialize_timeout",
                "wall_s": time.perf_counter() - t0,
            }

        _send_msg(proc, {"jsonrpc": "2.0", "method": "initialized", "params": {}})
        text = abs_file.read_text(encoding="utf-8", errors="replace")
        _send_msg(proc, {
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": {
                    "uri": file_uri,
                    "languageId": LANGUAGE_IDS.get(language, language),
                    "version": 1,
                    "text": text,
                }
            },
        })

        # Settle for cold indexing; retry up to 3 times if empty
        ref_files: set[str] = set()
        locations_count = 0
        req_id = 2
        for attempt in range(3):
            if attempt > 0:
                time.sleep(min(2.0, max(0.0, deadline - time.monotonic())))
            if time.monotonic() >= deadline:
                break
            _send_msg(proc, {
                "jsonrpc": "2.0",
                "id": req_id,
                "method": "textDocument/references",
                "params": {
                    "textDocument": {"uri": file_uri},
                    "position": {"line": max(0, line_1based - 1), "character": max(0, col_0based)},
                    "context": {"includeDeclaration": False},
                },
            })
            resp = _wait_for_response(proc, req_id, deadline)
            req_id += 1
            if resp is None:
                return {
                    "ok": False,
                    "files": [],
                    "locations": 0,
                    "error": "references_timeout",
                    "wall_s": time.perf_counter() - t0,
                }
            if "error" in resp and resp["error"]:
                return {
                    "ok": False,
                    "files": [],
                    "locations": 0,
                    "error": str(resp["error"].get("message", "lsp_error")),
                    "wall_s": time.perf_counter() - t0,
                }
            locs = resp.get("result") or []
            locations_count = len(locs)
            for loc in locs:
                uri = loc.get("uri")
                if uri:
                    rel = uri_to_relpath(uri, root)
                    if rel:
                        ref_files.add(rel)
            if ref_files:
                break

        try:
            _send_msg(proc, {"jsonrpc": "2.0", "id": req_id, "method": "shutdown", "params": None})
            _send_msg(proc, {"jsonrpc": "2.0", "method": "exit", "params": None})
        except OSError:
            pass
        return {
            "ok": True,
            "files": sorted(ref_files),
            "locations": locations_count,
            "error": None,
            "wall_s": time.perf_counter() - t0,
        }
    finally:
        try:
            proc.terminate()
            proc.wait(timeout=1.5)
        except Exception:
            try:
                proc.kill()
            except Exception:
                pass
