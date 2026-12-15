"""Shared subprocess harness for invoking the real `devmap` CLI binary.

Requires an explicit `DEVMAP_BIN` environment variable or a compiled `devmap`
binary under `rust/target/{release,debug}/devmap`. Fails immediately if the
binary is missing, non-executable, returns a non-zero exit code, or emits
invalid/empty JSON when JSON output is requested.

Child process peak RSS is measured from the `devmap` child process itself via
`os.wait4` (`ru_maxrss`), never from the Python test process (`RUSAGE_SELF`).
"""

from __future__ import annotations

from dataclasses import dataclass
import json
import os
from pathlib import Path
import subprocess
import sys
import time
from typing import Any, Dict, List, Optional, Sequence


_REPO_ROOT = Path(__file__).resolve().parents[2]


@dataclass(frozen=True)
class DevmapResult:
    payload: Optional[Dict[str, Any]]
    stdout: str
    stderr: str
    returncode: int
    peak_rss_mb: float
    elapsed_s: float


def resolve_devmap_bin(explicit_bin: Optional[str] = None) -> Path:
    """Resolve and validate the compiled `devmap` executable.

    Resolution order:
    1. `explicit_bin` argument if provided.
    2. `DEVMAP_BIN` environment variable if present (fails immediately if
       empty, nonexistent, or not executable; never falls back).
    3. Compiled workspace binary at `rust/target/release/devmap` or
       `rust/target/debug/devmap`.
    """
    if explicit_bin is not None:
        candidate = Path(explicit_bin)
        _require_executable(candidate, source="explicit devmap_bin argument")
        return candidate

    env_val = os.environ.get("DEVMAP_BIN")
    if env_val is not None:
        if not env_val.strip():
            raise FileNotFoundError(
                "DEVMAP_BIN is set but empty; provide a valid path to the compiled devmap binary."
            )
        candidate = Path(env_val)
        _require_executable(candidate, source="DEVMAP_BIN")
        return candidate

    suffix = ".exe" if sys.platform == "win32" else ""
    for profile in ("release", "debug"):
        candidate = _REPO_ROOT / "rust" / "target" / profile / f"devmap{suffix}"
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return candidate

    raise FileNotFoundError(
        "Compiled devmap binary not found. Set DEVMAP_BIN or build it with "
        "`cargo build --manifest-path rust/Cargo.toml --locked -p devmap-cli --bin devmap`."
    )


def _require_executable(path: Path, *, source: str) -> None:
    if not path.is_file():
        raise FileNotFoundError(f"devmap binary from {source} does not exist: {path}")
    if not os.access(path, os.X_OK):
        raise PermissionError(f"devmap binary from {source} is not executable: {path}")


def _ru_maxrss_to_mb(ru_maxrss: int) -> float:
    # On macOS, ru_maxrss is in bytes; on Linux, it is in KiB.
    if sys.platform == "darwin":
        return ru_maxrss / (1024.0 * 1024.0)
    return ru_maxrss / 1024.0


def run_devmap(
    args: Sequence[str],
    *,
    cwd: Path | str,
    devmap_bin: Optional[Path | str] = None,
    timeout: float = 120.0,
    expect_json: bool = True,
    check: bool = True,
) -> DevmapResult:
    """Execute the real `devmap` binary as a child process and measure its peak RSS."""
    binary = resolve_devmap_bin(str(devmap_bin) if devmap_bin is not None else None)
    cmd: List[str] = [str(binary), "--no-daemon", "--progress", "never", *args]

    t0 = time.perf_counter()
    proc = subprocess.Popen(
        cmd,
        cwd=str(cwd),
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )

    try:
        if hasattr(os, "wait4"):
            # Read pipes before wait4 to avoid pipe buffer deadlocks.
            stdout_bytes = proc.stdout.read() if proc.stdout is not None else b""
            stderr_bytes = proc.stderr.read() if proc.stderr is not None else b""
            if proc.stdout is not None:
                proc.stdout.close()
            if proc.stderr is not None:
                proc.stderr.close()
            _, status, rusage = os.wait4(proc.pid, 0)
            returncode = os.waitstatus_to_exitcode(status)
            proc.returncode = returncode
            peak_rss_mb = _ru_maxrss_to_mb(rusage.ru_maxrss)
        else:
            stdout_bytes, stderr_bytes = proc.communicate(timeout=timeout)
            returncode = proc.returncode
            peak_rss_mb = 0.0
    except Exception:
        if proc.poll() is None:
            proc.kill()
            proc.wait()
        raise

    elapsed_s = time.perf_counter() - t0
    stdout = stdout_bytes.decode("utf-8", errors="replace")
    stderr = stderr_bytes.decode("utf-8", errors="replace")

    if check and returncode != 0:
        raise RuntimeError(
            f"devmap command failed (exit {returncode}): {' '.join(cmd)}\n"
            f"stdout: {stdout[:1000]}\nstderr: {stderr[:1000]}"
        )

    payload: Optional[Dict[str, Any]] = None
    if expect_json and returncode == 0:
        stripped = stdout.strip()
        if not stripped:
            raise RuntimeError(
                f"devmap returned empty stdout for JSON command: {' '.join(cmd)}\n"
                f"stderr: {stderr[:1000]}"
            )
        try:
            parsed = json.loads(stripped)
        except json.JSONDecodeError as exc:
            raise RuntimeError(
                f"devmap returned invalid JSON for command: {' '.join(cmd)}\n"
                f"error: {exc}\nstdout: {stdout[:1000]}"
            ) from exc
        if not isinstance(parsed, dict):
            raise RuntimeError(
                f"devmap returned non-object JSON ({type(parsed).__name__}) for command: {' '.join(cmd)}"
            )
        payload = parsed

    return DevmapResult(
        payload=payload,
        stdout=stdout,
        stderr=stderr,
        returncode=returncode,
        peak_rss_mb=peak_rss_mb,
        elapsed_s=elapsed_s,
    )


def build_index(
    repo_dir: Path | str,
    db_path: Path | str,
    *,
    devmap_bin: Optional[Path | str] = None,
) -> DevmapResult:
    """Run `devmap build --root <repo_dir> --db <db_path> --json`."""
    return run_devmap(
        ["build", "--root", str(repo_dir), "--db", str(db_path), "--json"],
        cwd=repo_dir,
        devmap_bin=devmap_bin,
        expect_json=True,
    )
