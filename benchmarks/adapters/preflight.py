"""Live-binary preflight checks for peer adapter plugins."""
from __future__ import annotations

import os
from pathlib import Path
import shutil
import subprocess
import tempfile
from typing import Any

from .base import PeerAdapterPlugin, PeerContext, PreflightResult
from .mcp_stdio import McpStdioClient, McpStdioError


def _offline_preflight_env(state: Path, extra: dict[str, str]) -> dict[str, str]:
    env = {
        k: v
        for k, v in os.environ.items()
        if k in ("PATH", "HOME", "TMPDIR", "LANG", "LC_ALL", "USER", "LOGNAME", "SystemRoot")
    }
    env.update({
        "XDG_CONFIG_HOME": str(state / "config"),
        "XDG_CACHE_HOME": str(state / "cache"),
        "XDG_DATA_HOME": str(state / "data"),
        "GIT_TERMINAL_PROMPT": "0",
        "GIT_CONFIG_GLOBAL": "/dev/null",
        "GOPROXY": "off",
        "CARGO_NET_OFFLINE": "true",
        "NO_PROXY": "*",
        "DO_NOT_TRACK": "1",
        "NO_COLOR": "1",
    })
    env.update(extra)
    return env


def _resolve_binary(binary: str | Path) -> Path | None:
    raw = str(binary).strip()
    if not raw:
        return None
    p = Path(raw)
    if p.is_file() and os.access(p, os.X_OK):
        return p.resolve()
    found = shutil.which(raw)
    if found:
        return Path(found).resolve()
    return None


def run_preflight(
    plugin: PeerAdapterPlugin,
    binary: str | Path,
    *,
    cwd: Path | None = None,
    state_dir: Path | None = None,
    language: str | None = None,
    timeout: float = 15.0,
) -> PreflightResult:
    """Verify binary availability, version output, CLI `--help` flags, and MCP `tools/list`."""
    resolved = _resolve_binary(binary)
    if resolved is None:
        return PreflightResult(
            peer=plugin.name,
            binary=str(binary),
            ok=False,
            version="missing",
            checks=[{"kind": "binary", "ok": False, "error": f"binary not found or not executable: {binary}"}],
            errors=[f"binary not found or not executable: {binary}"],
        )

    owns_temp = state_dir is None
    temp_ctx = tempfile.TemporaryDirectory(prefix=f"preflight-{plugin.name}-") if owns_temp else None
    try:
        base_state = Path(temp_ctx.name) if temp_ctx is not None else state_dir
        assert base_state is not None
        probe_root = cwd if cwd is not None else (base_state / "repo")
        probe_root.mkdir(parents=True, exist_ok=True)
        probe_state = base_state / "state"
        probe_state.mkdir(parents=True, exist_ok=True)

        ctx = PeerContext(
            binary=str(resolved),
            root=probe_root,
            state=probe_state,
            project=f"preflight-{plugin.name}",
            language=language,
            cbm_persistence=True,
        )
        spec = plugin.preflight_spec(ctx)
        env = _offline_preflight_env(probe_state, plugin.env_overrides(probe_state))

        checks: list[dict[str, Any]] = []
        errors: list[str] = []
        version = "unknown"

        # 1. Version probe
        if spec.version_args:
            ver_cmd = [str(resolved), *spec.version_args]
            try:
                proc = subprocess.run(
                    ver_cmd,
                    cwd=str(probe_root),
                    env=env,
                    capture_output=True,
                    text=True,
                    encoding="utf-8",
                    errors="replace",
                    timeout=timeout,
                )
                combined = (proc.stdout or proc.stderr or "").strip()
                first_line = combined.splitlines()[0].strip()[:200] if combined else ""
                if proc.returncode == 0 and first_line:
                    version = first_line
                    checks.append({"kind": "version", "argv": ver_cmd, "ok": True, "version": version})
                else:
                    err = (
                        f"version probe {' '.join(ver_cmd)} failed (exit {proc.returncode})"
                        + (f": {first_line}" if first_line else ": empty output")
                    )
                    errors.append(err)
                    checks.append({"kind": "version", "argv": ver_cmd, "ok": False, "error": err})
            except (OSError, subprocess.SubprocessError) as exc:
                err = f"version probe {' '.join(ver_cmd)} errored: {exc}"
                errors.append(err)
                checks.append({"kind": "version", "argv": ver_cmd, "ok": False, "error": err})

        # 2. Help probes for required subcommands and flags
        for probe in spec.help_probes:
            help_cmd = [str(resolved), *probe.args]
            try:
                proc = subprocess.run(
                    help_cmd,
                    cwd=str(probe_root),
                    env=env,
                    capture_output=True,
                    text=True,
                    encoding="utf-8",
                    errors="replace",
                    timeout=timeout,
                )
                text = (proc.stdout or "") + "\n" + (proc.stderr or "")
                if proc.returncode != 0:
                    err = f"help probe {' '.join(probe.args)} exited {proc.returncode}: {text.strip()[:200]}"
                    errors.append(err)
                    checks.append({
                        "kind": "help",
                        "args": list(probe.args),
                        "ok": False,
                        "missing_tokens": list(probe.required_tokens),
                        "error": err,
                    })
                    continue
                missing = [tok for tok in probe.required_tokens if tok not in text]
                if missing:
                    err = f"help probe {' '.join(probe.args)} missing required token(s): {', '.join(missing)}"
                    errors.append(err)
                    checks.append({
                        "kind": "help",
                        "args": list(probe.args),
                        "ok": False,
                        "missing_tokens": missing,
                        "error": err,
                    })
                else:
                    checks.append({
                        "kind": "help",
                        "args": list(probe.args),
                        "ok": True,
                        "verified_tokens": list(probe.required_tokens),
                    })
            except (OSError, subprocess.SubprocessError) as exc:
                err = f"help probe {' '.join(probe.args)} errored: {exc}"
                errors.append(err)
                checks.append({"kind": "help", "args": list(probe.args), "ok": False, "error": err})

        # 3. MCP stdio tools/list probe for MCP-capable peers
        caps = plugin.capabilities()
        if caps.mcp_server and spec.required_mcp_tools:
            server_spec = plugin.server_command(ctx)
            if server_spec is None:
                err = f"{plugin.name} declares mcp_server=True but server_command() returned None"
                errors.append(err)
                checks.append({"kind": "mcp_tools", "ok": False, "error": err})
            else:
                mcp_env = {**env, **server_spec.env_overrides}
                mcp_cwd = server_spec.cwd or probe_root
                try:
                    with McpStdioClient(server_spec.argv, mcp_cwd, mcp_env) as client:
                        client.initialize(timeout=timeout)
                        advertised = sorted(client.tools.keys())
                        missing_tools = [t for t in spec.required_mcp_tools if t not in client.tools]
                        if missing_tools:
                            err = (
                                f"MCP tools/list missing required tool(s): {', '.join(missing_tools)} "
                                f"(advertised: {', '.join(advertised) or 'none'})"
                            )
                            errors.append(err)
                            checks.append({
                                "kind": "mcp_tools",
                                "ok": False,
                                "advertised": advertised,
                                "missing_tools": missing_tools,
                                "error": err,
                            })
                        else:
                            checks.append({
                                "kind": "mcp_tools",
                                "ok": True,
                                "advertised": advertised,
                                "verified_tools": list(spec.required_mcp_tools),
                            })
                except (McpStdioError, OSError) as exc:
                    err = f"MCP tools/list probe failed: {exc}"
                    errors.append(err)
                    checks.append({"kind": "mcp_tools", "ok": False, "error": err})

        return PreflightResult(
            peer=plugin.name,
            binary=str(resolved),
            ok=len(errors) == 0,
            version=version,
            checks=checks,
            errors=errors,
        )
    finally:
        if temp_ctx is not None:
            temp_ctx.cleanup()


def run_preflight_suite(
    targets: list[tuple[PeerAdapterPlugin, str | Path]],
    *,
    timeout: float = 15.0,
) -> dict[str, Any]:
    """Run preflight probes across all `(plugin, binary)` pairs and aggregate pass/fail."""
    results: list[dict[str, Any]] = []
    all_ok = True
    for plugin, binary in targets:
        res = run_preflight(plugin, binary, timeout=timeout)
        results.append(res.to_dict())
        if not res.ok:
            all_ok = False
    return {
        "ok": all_ok,
        "checked": len(results),
        "failed": sum(1 for r in results if not r["ok"]),
        "adapters": results,
    }
