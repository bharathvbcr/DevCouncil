#!/usr/bin/env python3
"""Public compiler-verified dead-symbol calibration harness for DevMap.

Runs `devmap build` and `devmap --json dead` on pinned public Go, Rust (including
`bharathvbcr/GitPulse`), and TS/TSX repositories inside isolated temporary git
worktrees. For every 0.9-tier (confident-branch) dead symbol in scope, deletes
the symbol in the temporary worktree and runs the native compiler/test check:
  - Rust:    `cargo check --tests`
  - Go:      `go test ./...`
  - TS/TSX:  `tsc --noEmit`

Also runs side-by-side dead-symbol baselines on the same pinned commits:
  - Rust:    `rustc -W dead_code` (`RUSTFLAGS="-W dead_code" cargo check --tests --message-format=json`)
  - Go:      `deadcode` (`golang.org/x/tools/cmd/deadcode`)
  - TS/TSX:  `knip` (`npx --yes knip --reporter json`)

Writes machine-readable JSON (`summary.json`) and Markdown (`REPORT.md`) reports
under `DevCouncil/benchmarks/results/dead-symbol-calibration/`.
"""

from __future__ import annotations

import argparse
import dataclasses
import datetime as dt
import hashlib
import json
import os
import platform
import re
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any, Dict, List, Optional, Set, Tuple


REPO_ROOT = Path(__file__).resolve().parents[1]
DEFAULT_OUT_DIR = REPO_ROOT / "benchmarks" / "results" / "dead-symbol-calibration"
BREAKAGE_GATE_MAX_RATE = 0.05  # 5% maximum broken builds


@dataclasses.dataclass
class RepoTarget:
    name: str
    repo_url: str
    local_path: Path
    languages: List[str]
    check_kind: str  # "rust" | "go" | "ts"
    # Optional subdirectory prefixes to include in deletion verification
    # (e.g. "crates/waylode-worktree" for GitPulse or "packages/zod" for zod)
    path_prefixes: List[str] = dataclasses.field(default_factory=list)
    # Working directory relative to worktree root for compiler/baseline commands
    check_subdir: str = "."
    # Optional extra args for cargo check / go test / tsc
    check_args: List[str] = dataclasses.field(default_factory=list)
    # Optional warm CARGO_TARGET_DIR to avoid cold rebuilds per symbol
    cargo_target_dir: Optional[Path] = None
    # Max symbols to verify per repo (0 = all)
    max_symbols: int = 0


def find_devmap_bin() -> str:
    env_bin = os.environ.get("DEVMAP_BIN")
    if env_bin and Path(env_bin).is_file() and os.access(env_bin, os.X_OK):
        return env_bin
    for cand in (
        REPO_ROOT / "rust" / "target" / "release" / "devmap",
        REPO_ROOT / "rust" / "target" / "debug" / "devmap",
    ):
        if cand.is_file() and os.access(cand, os.X_OK):
            return str(cand)
    found = shutil.which("devmap")
    if found:
        return found
    raise RuntimeError("devmap binary not found; build it or set DEVMAP_BIN")


def run_cmd(
    cmd: List[str],
    cwd: Path,
    env: Optional[Dict[str, str]] = None,
    timeout: int = 240,
) -> subprocess.CompletedProcess[str]:
    merged_env = os.environ.copy()
    if env:
        merged_env.update(env)
    return subprocess.run(
        cmd,
        cwd=str(cwd),
        env=merged_env,
        capture_output=True,
        text=True,
        timeout=timeout,
        check=False,
    )


def git_head_sha(repo_path: Path) -> str:
    p = run_cmd(["git", "rev-parse", "HEAD"], cwd=repo_path, timeout=15)
    if p.returncode != 0:
        raise RuntimeError(f"git rev-parse HEAD failed in {repo_path}: {p.stderr}")
    return p.stdout.strip()


def symbol_identity_hash(file_path: str, symbol_name: str) -> str:
    raw = f"{file_path}::{symbol_name}".encode("utf-8")
    return "h:" + hashlib.sha256(raw).hexdigest()[:12]


def detect_language(file_path: str) -> str:
    ext = Path(file_path).suffix.lower()
    return {
        ".rs": "rust",
        ".go": "go",
        ".ts": "typescript",
        ".tsx": "tsx",
        ".js": "javascript",
        ".jsx": "jsx",
    }.get(ext, "other")


def lookup_symbol_span(
    db_path: Path, file_path: str, symbol_name: str
) -> Optional[Tuple[int, int, str]]:
    """Look up exact byte span (span_start, span_end, kind) in devmap.sqlite."""
    conn = sqlite3.connect(str(db_path))
    try:
        q = """
        SELECT n.span_start, n.span_end, n.kind
        FROM payload_nodes n
        JOIN file_payloads fp ON n.payload_id = fp.payload_id
        JOIN paths p ON fp.file_id = p.id
        WHERE p.path = ?
          AND (n.qualified_name = ? OR n.name = ? OR n.qualified_name LIKE ?)
        ORDER BY
          CASE
            WHEN n.qualified_name = ? THEN 0
            WHEN n.name = ? THEN 1
            ELSE 2
          END,
          n.span_start ASC
        LIMIT 1
        """
        full_qname = f"{file_path}::{symbol_name}"
        leaf = symbol_name.rsplit(".", 1)[-1]
        row = conn.execute(
            q,
            (
                file_path,
                full_qname,
                leaf,
                f"%::{symbol_name}",
                full_qname,
                leaf,
            ),
        ).fetchone()
        if row:
            return int(row[0]), int(row[1]), str(row[2])
        return None
    finally:
        conn.close()


def expand_deletion_span(
    src: bytes, start: int, end: int, language: str, kind: str
) -> Tuple[int, int]:
    """Expand a tree-sitter symbol byte span to include attached attributes/trailing commas
    so deletion does not leave syntax errors like dangling `#[allow(...)]` attributes.
    """
    n = len(src)
    start = max(0, min(start, n))
    end = max(start, min(end, n))

    # Walk backwards over whole lines containing only attributes / doc comments in Rust
    if language == "rust":
        line_start = src.rfind(b"\n", 0, start)
        line_start = 0 if line_start == -1 else line_start + 1
        prefix = src[line_start:start]
        if prefix.strip() == b"":
            start = line_start
            # Also consume preceding #[...] attribute lines or /// doc comments
            cur = start
            while cur > 0:
                prev_nl = src.rfind(b"\n", 0, cur - 1)
                prev_start = 0 if prev_nl == -1 else prev_nl + 1
                prev_line = src[prev_start:cur].strip()
                if (
                    prev_line.startswith(b"#[")
                    or prev_line.startswith(b"///")
                    or prev_line.startswith(b"//!")
                ):
                    cur = prev_start
                else:
                    break
            start = cur

    # Consume trailing comma (for struct fields / enum variants / object properties)
    # or trailing semicolon + newline
    tail = end
    while tail < n and src[tail : tail + 1] in (b" ", b"\t"):
        tail += 1
    if tail < n and src[tail : tail + 1] in (b",", b";"):
        tail += 1
    if tail < n and src[tail : tail + 1] == b"\r":
        tail += 1
    if tail < n and src[tail : tail + 1] == b"\n":
        tail += 1

    return start, tail


def delete_symbol_in_file(
    wt_root: Path, file_path: str, span_start: int, span_end: int, language: str, kind: str
) -> bool:
    abs_path = wt_root / file_path
    if not abs_path.is_file():
        return False
    raw = abs_path.read_bytes()
    s, e = expand_deletion_span(raw, span_start, span_end, language, kind)
    if s >= e or e > len(raw):
        return False
    updated = raw[:s] + raw[e:]
    abs_path.write_bytes(updated)
    return True


def restore_file(wt_root: Path, file_path: str) -> None:
    run_cmd(["git", "checkout", "--", file_path], cwd=wt_root, timeout=30)


def parse_tsc_errors(output: str) -> Set[str]:
    """Extract normalized error lines (`file(line,col): error TSxxxx:`) for baseline diffing."""
    errs: Set[str] = set()
    for line in output.splitlines():
        if ": error TS" in line:
            # Strip line/col numbers so shifting lines after deletion doesn't look like a new error
            norm = re.sub(r"\(\d+,\d+\):", "(*,*):", line.strip())
            errs.add(norm)
    return errs


def run_compiler_check(
    target: RepoTarget, wt_root: Path, baseline_tsc_errors: Optional[Set[str]] = None
) -> Tuple[bool, str]:
    check_cwd = wt_root / target.check_subdir
    env: Dict[str, str] = {}

    if target.check_kind == "rust":
        if target.cargo_target_dir:
            env["CARGO_TARGET_DIR"] = str(target.cargo_target_dir)
        env["CARGO_INCREMENTAL"] = "0"
        cmd = ["cargo", "check", "--tests", *target.check_args]
        p = run_cmd(cmd, cwd=check_cwd, env=env, timeout=240)
        ok = p.returncode == 0
        snippet = "" if ok else (p.stderr or p.stdout)[-600:]
        return ok, snippet

    if target.check_kind == "go":
        cmd = ["go", "test", *target.check_args] if target.check_args else ["go", "test", "./..."]
        p = run_cmd(cmd, cwd=check_cwd, env=env, timeout=240)
        ok = p.returncode == 0
        snippet = "" if ok else (p.stderr or p.stdout)[-600:]
        return ok, snippet

    if target.check_kind == "ts":
        tsc_bin = wt_root / "node_modules" / ".bin" / "tsc"
        if not tsc_bin.exists():
            tsc_bin = check_cwd / "node_modules" / ".bin" / "tsc"
        cmd = [str(tsc_bin), "--noEmit", *target.check_args]
        p = run_cmd(cmd, cwd=check_cwd, env=env, timeout=180)
        if p.returncode == 0:
            return True, ""
        if baseline_tsc_errors is not None:
            now_errs = parse_tsc_errors(p.stdout + "\n" + p.stderr)
            new_errs = now_errs - baseline_tsc_errors
            if not new_errs:
                return True, ""
            return False, "\n".join(sorted(new_errs)[:5])
        return False, (p.stdout + "\n" + p.stderr)[-600:]

    raise ValueError(f"Unknown check_kind: {target.check_kind}")


def run_rust_baseline(target: RepoTarget, wt_root: Path) -> Dict[str, Any]:
    check_cwd = wt_root / target.check_subdir
    env = {"CARGO_INCREMENTAL": "0"}
    if target.cargo_target_dir:
        env["CARGO_TARGET_DIR"] = str(target.cargo_target_dir)
    # `cargo check --tests` runs rustc with `-W dead_code` (enabled by default)
    # without LLVM codegen, reusing the warm CARGO_TARGET_DIR in seconds.
    cmd = ["cargo", "check", "--tests", "--message-format=json", *target.check_args]
    p = run_cmd(cmd, cwd=check_cwd, env=env, timeout=180)
    warnings: List[Dict[str, Any]] = []
    seen: Set[Tuple[str, str]] = set()
    for line in p.stdout.splitlines():
        if not line.startswith("{"):
            continue
        try:
            msg = json.loads(line)
        except json.JSONDecodeError:
            continue
        if msg.get("reason") != "compiler-message":
            continue
        inner = msg.get("message", {})
        code = (inner.get("code") or {}).get("code", "")
        if code != "dead_code":
            continue
        spans = inner.get("spans") or []
        file_name = spans[0].get("file_name", "") if spans else ""
        rendered = inner.get("message", "")
        # Extract symbol name from e.g. "function `foo` is never used" or "field `bar` is never read"
        m = re.search(r"`([^`]+)`", rendered)
        sym = m.group(1) if m else rendered
        key = (file_name, sym)
        if key not in seen:
            seen.add(key)
            warnings.append({"file_path": file_name, "symbol_name": sym, "message": rendered})
    return {
        "tool": "rustc -W dead_code",
        "exit_code": p.returncode,
        "dead_count": len(warnings),
        "symbols": warnings,
    }


def run_go_baseline(target: RepoTarget, wt_root: Path) -> Dict[str, Any]:
    check_cwd = wt_root / target.check_subdir
    deadcode_bin = shutil.which("deadcode") or str(Path.home() / "go" / "bin" / "deadcode")
    if not Path(deadcode_bin).is_file():
        return {"tool": "deadcode", "available": False, "dead_count": 0, "symbols": []}
    args = target.check_args if target.check_args else ["./..."]
    cmd = [deadcode_bin, "-test", *args]
    p = run_cmd(cmd, cwd=check_cwd, timeout=180)
    symbols: List[Dict[str, Any]] = []
    for line in p.stdout.splitlines():
        line = line.strip()
        if not line or "unreachable func:" not in line:
            continue
        # Format: path/file.go:123:6: unreachable func: FuncName
        parts = line.split("unreachable func:", 1)
        loc = parts[0].strip().rstrip(":")
        sym = parts[1].strip()
        file_part = loc.split(":", 1)[0]
        symbols.append({"file_path": file_part, "symbol_name": sym, "raw": line})
    return {
        "tool": "deadcode -test",
        "available": True,
        "exit_code": p.returncode,
        "dead_count": len(symbols),
        "symbols": symbols,
    }


def run_ts_baseline(target: RepoTarget, wt_root: Path) -> Dict[str, Any]:
    check_cwd = wt_root / target.check_subdir
    cmd = ["npx", "--yes", "knip", "--reporter", "json"]
    p = run_cmd(cmd, cwd=check_cwd, timeout=180)
    symbols: List[Dict[str, Any]] = []
    parsed_ok = False
    try:
        data = json.loads(p.stdout)
        parsed_ok = True
        for f in data.get("files", []):
            symbols.append({"file_path": f, "symbol_name": "<file>", "kind": "unused_file"})
        for issue in data.get("issues", []):
            fp = issue.get("file", "")
            for bucket in ("exports", "types", "enumMembers", "classMembers", "nsExports", "nsTypes"):
                for item in issue.get(bucket, []):
                    name = item.get("name", "") if isinstance(item, dict) else str(item)
                    if name:
                        symbols.append({"file_path": fp, "symbol_name": name, "kind": bucket})
    except (json.JSONDecodeError, TypeError):
        pass
    return {
        "tool": "knip --reporter json",
        "available": parsed_ok,
        "exit_code": p.returncode,
        "dead_count": len(symbols),
        "symbols": symbols,
    }


def collect_tool_versions(devmap_bin: str) -> Dict[str, str]:
    versions: Dict[str, str] = {}
    checks = [
        ("devmap", [devmap_bin, "--version"]),
        ("rustc", ["rustc", "--version"]),
        ("cargo", ["cargo", "--version"]),
        ("go", ["go", "version"]),
        ("node", ["node", "--version"]),
        ("python", ["python3", "--version"]),
    ]
    for key, cmd in checks:
        try:
            p = subprocess.run(cmd, capture_output=True, text=True, timeout=15, check=False)
            versions[key] = (p.stdout or p.stderr).strip().splitlines()[0] if (p.stdout or p.stderr) else "unknown"
        except Exception as exc:
            versions[key] = f"unavailable ({exc})"
    deadcode_bin = shutil.which("deadcode") or str(Path.home() / "go" / "bin" / "deadcode")
    versions["go_deadcode"] = deadcode_bin if Path(deadcode_bin).is_file() else "unavailable"
    return versions


def collect_hardware_info() -> Dict[str, Any]:
    mem_kb = 0
    try:
        with open("/proc/meminfo", encoding="utf-8") as fh:
            for line in fh:
                if line.startswith("MemTotal:"):
                    mem_kb = int(line.split()[1])
                    break
    except OSError:
        pass
    return {
        "os": platform.platform(),
        "machine": platform.machine(),
        "cpu_count": os.cpu_count(),
        "ram_gib": round(mem_kb / (1024 * 1024), 2) if mem_kb else None,
    }


def calibrate_repo(target: RepoTarget, devmap_bin: str) -> Dict[str, Any]:
    commit = git_head_sha(target.local_path)
    print(f"[calibrate] {target.name} @ {commit[:12]} ({target.check_kind})...", flush=True)

    with tempfile.TemporaryDirectory(prefix=f"devmap-calib-{target.name}-") as tmp:
        tmp_path = Path(tmp)
        wt_root = tmp_path / "wt"
        db_path = tmp_path / "devmap.sqlite"

        wt_add = run_cmd(
            ["git", "worktree", "add", "--detach", str(wt_root), commit],
            cwd=target.local_path,
            timeout=60,
        )
        if wt_add.returncode != 0:
            raise RuntimeError(f"git worktree add failed for {target.name}: {wt_add.stderr}")

        try:
            # Symlink node_modules for TS/TSX repos so tsc & knip run without re-installing
            if target.check_kind == "ts":
                src_nm = target.local_path / "node_modules"
                if src_nm.is_dir() and not (wt_root / "node_modules").exists():
                    os.symlink(src_nm, wt_root / "node_modules")
                sub_nm = target.local_path / target.check_subdir / "node_modules"
                if (
                    target.check_subdir != "."
                    and sub_nm.is_dir()
                    and not (wt_root / target.check_subdir / "node_modules").exists()
                ):
                    os.symlink(sub_nm, wt_root / target.check_subdir / "node_modules")

            # 1. Build devmap index & query dead symbols
            t0 = time.monotonic()
            b = run_cmd(
                [devmap_bin, "--db", str(db_path), "--root", str(wt_root), "build", "."],
                cwd=wt_root,
                timeout=240,
            )
            build_ms = round((time.monotonic() - t0) * 1000.0, 1)
            if b.returncode != 0:
                raise RuntimeError(f"devmap build failed on {target.name}: {b.stderr}")

            d = run_cmd(
                [
                    devmap_bin,
                    "--db",
                    str(db_path),
                    "--root",
                    str(wt_root),
                    "--json",
                    "dead",
                    "--budget",
                    "100000",
                    "--max-json-bytes",
                    "16777216",
                ],
                cwd=wt_root,
                timeout=120,
            )
            if d.returncode != 0:
                raise RuntimeError(f"devmap dead failed on {target.name}: {d.stderr}")
            dead_payload = json.loads(d.stdout)

            # Filter to 0.9-tier symbols in target languages and path_prefixes
            candidates = []
            for item in dead_payload.get("items", []):
                conf = float(item.get("confidence", 0.0))
                reason = item.get("exemption_reason") or ""
                in_confident = conf >= 0.89 or reason.startswith("confident_tier_unproven")
                if not in_confident:
                    continue
                fp = item.get("file_path", "")
                lang = detect_language(fp)
                if lang not in target.languages:
                    continue
                if target.path_prefixes and not any(
                    fp.startswith(pref) for pref in target.path_prefixes
                ):
                    continue
                candidates.append(item)

            if target.max_symbols > 0:
                candidates = candidates[: target.max_symbols]

            # 2. Verify baseline compiler check passes cleanly before deleting anything
            baseline_tsc_errors: Optional[Set[str]] = None
            if target.check_kind == "ts":
                check_cwd = wt_root / target.check_subdir
                tsc_bin = wt_root / "node_modules" / ".bin" / "tsc"
                if not tsc_bin.exists():
                    tsc_bin = check_cwd / "node_modules" / ".bin" / "tsc"
                p_base = run_cmd([str(tsc_bin), "--noEmit", *target.check_args], cwd=check_cwd, timeout=180)
                if p_base.returncode != 0:
                    baseline_tsc_errors = parse_tsc_errors(p_base.stdout + "\n" + p_base.stderr)
                else:
                    baseline_tsc_errors = set()
                baseline_ok = True
            else:
                baseline_ok, baseline_err = run_compiler_check(target, wt_root)
                if not baseline_ok:
                    raise RuntimeError(
                        f"Baseline compiler check failed on {target.name}: {baseline_err}"
                    )

            # 3. Verify each 0.9-tier dead symbol by deleting it and running the compiler
            verifications: List[Dict[str, Any]] = []
            for idx, item in enumerate(candidates, 1):
                fp = item["file_path"]
                sym = item["symbol_name"]
                lang = detect_language(fp)
                span = lookup_symbol_span(db_path, fp, sym)
                if span is None:
                    verifications.append(
                        {
                            "file_path": fp,
                            "symbol_name": sym,
                            "symbol_hash": symbol_identity_hash(fp, sym),
                            "language": lang,
                            "confidence": round(float(item["confidence"]), 2),
                            "status": "span_not_found",
                            "compiles_after_deletion": None,
                        }
                    )
                    continue

                span_start, span_end, kind = span
                deleted = delete_symbol_in_file(wt_root, fp, span_start, span_end, lang, kind)
                if not deleted:
                    verifications.append(
                        {
                            "file_path": fp,
                            "symbol_name": sym,
                            "symbol_hash": symbol_identity_hash(fp, sym),
                            "language": lang,
                            "kind": kind,
                            "confidence": round(float(item["confidence"]), 2),
                            "status": "delete_skipped",
                            "compiles_after_deletion": None,
                        }
                    )
                    continue

                try:
                    ok, snippet = run_compiler_check(target, wt_root, baseline_tsc_errors)
                finally:
                    restore_file(wt_root, fp)

                verifications.append(
                    {
                        "file_path": fp,
                        "symbol_name": sym,
                        "symbol_hash": symbol_identity_hash(fp, sym),
                        "language": lang,
                        "kind": kind,
                        "confidence": round(float(item["confidence"]), 2),
                        "status": "verified_dead" if ok else "broken_build",
                        "compiles_after_deletion": ok,
                        "verdict": "dead_true" if ok else "dead_false",
                        "compiler_error": "" if ok else snippet,
                    }
                )
                print(
                    f"  [{idx}/{len(candidates)}] {fp}::{sym} ({lang}/{kind}) -> "
                    f"{'OK (dead_true)' if ok else 'BROKEN (dead_false)'}",
                    flush=True,
                )

            # 4. Run side-by-side baseline tool on the exact same pinned commit
            if target.check_kind == "rust":
                baseline = run_rust_baseline(target, wt_root)
            elif target.check_kind == "go":
                baseline = run_go_baseline(target, wt_root)
            else:
                baseline = run_ts_baseline(target, wt_root)

            # Compute per-language tallies and baseline overlap
            by_lang: Dict[str, Dict[str, Any]] = {}
            for lang in target.languages:
                lang_rows = [v for v in verifications if v["language"] == lang and v["compiles_after_deletion"] is not None]
                broken = sum(1 for v in lang_rows if not v["compiles_after_deletion"])
                verified = sum(1 for v in lang_rows if v["compiles_after_deletion"])
                total = len(lang_rows)
                by_lang[lang] = {
                    "rows": total,
                    "verified_dead": verified,
                    "false_positive": broken,
                    "breakage_rate": round(broken / total, 4) if total > 0 else 0.0,
                    "precision": round(verified / total, 4) if total > 0 else None,
                }

            # Overlap with baseline tool
            base_names = {
                s.get("symbol_name", "").rsplit(".", 1)[-1]
                for s in baseline.get("symbols", [])
            }
            devmap_verified_names = {
                v["symbol_name"].rsplit(".", 1)[-1]
                for v in verifications
                if v.get("compiles_after_deletion") is True
            }
            overlap = sorted(devmap_verified_names & base_names)

            return {
                "name": target.name,
                "repo_url": target.repo_url,
                "commit": commit,
                "check_kind": target.check_kind,
                "check_subdir": target.check_subdir,
                "path_prefixes": target.path_prefixes,
                "devmap_build_ms": build_ms,
                "devmap_dead_truncated": dead_payload.get("truncated", False),
                "baseline_check_clean": baseline_ok and (not baseline_tsc_errors),
                "languages": by_lang,
                "baseline_tool": {
                    "tool": baseline.get("tool"),
                    "dead_count": baseline.get("dead_count", 0),
                    "overlap_with_devmap_verified": len(overlap),
                    "overlap_symbols": overlap[:25],
                },
                "verifications": verifications,
            }
        finally:
            run_cmd(
                ["git", "worktree", "remove", "--force", str(wt_root)],
                cwd=target.local_path,
                timeout=30,
            )


def render_markdown(report: Dict[str, Any]) -> str:
    lines = [
        "# Public Compiler-Verified Dead-Symbol Calibration Report",
        "",
        f"- **Generated (UTC):** `{report['generated_at']}`",
        f"- **DevMap binary:** `{report['tool_versions'].get('devmap', 'unknown')}`",
        f"- **Compilers / Baselines:**",
    ]
    for k, v in report["tool_versions"].items():
        if k != "devmap":
            lines.append(f"  - `{k}`: `{v}`")
    hw = report["hardware"]
    lines.extend([
        f"- **Hardware:** `{hw.get('os')}` · `{hw.get('cpu_count')}` vCPU · `{hw.get('ram_gib')} GiB RAM`",
        f"- **Gate threshold:** `<= 5.0%` broken builds per language and `> 0` compiler-verified public rows (failing languages are demoted out of `CONFIDENT_TIER_ELIGIBLE` to `0.4`).",
        "",
        "## Per-Language Gate Summary",
        "",
        "| Language | Public Rows Verified | Confirmed Dead (`dead_true`) | Broken Builds (`dead_false`) | Breakage Rate | Precision | Gate (`<= 5%` & `rows > 0`) |",
        "|---|---:|---:|---:|---:|---:|---|",
    ])
    for lang, stats in sorted(report["language_summary"].items()):
        rate_str = f"{stats['breakage_rate'] * 100:.2f}%" if stats["rows"] > 0 else "N/A"
        prec_str = f"{stats['precision'] * 100:.2f}%" if stats["precision"] is not None else "N/A"
        gate = "PASS" if stats["gate_passed"] else "FAIL (demote to 0.4)"
        lines.append(
            f"| `{lang}` | {stats['rows']} | {stats['verified_dead']} | {stats['false_positive']} | {rate_str} | {prec_str} | **{gate}** |"
        )

    lines.extend([
        "",
        "## Pinned Public Repositories & Side-by-Side Baselines",
        "",
        "| Repository | Pinned Commit | Language | DevMap `0.9` Verified | Broken Builds | Breakage | Baseline Tool | Baseline Dead Count | Overlap w/ DevMap Verified |",
        "|---|---|---|---|---:|---:|---|---:|---:|",
    ])
    for repo in report["repos"]:
        sha = repo["commit"][:12]
        base = repo["baseline_tool"]
        for lang, lstats in sorted(repo["languages"].items()):
            rate = f"{lstats['breakage_rate'] * 100:.1f}%" if lstats["rows"] > 0 else "—"
            lines.append(
                f"| [{repo['name']}]({repo['repo_url']}) | `{sha}` | `{lang}` | {lstats['rows']} | {lstats['false_positive']} | {rate} | `{base['tool']}` | {base['dead_count']} | {base['overlap_with_devmap_verified']} |"
            )

    broken_rows = []
    for repo in report["repos"]:
        for v in repo["verifications"]:
            if v.get("compiles_after_deletion") is False:
                broken_rows.append((repo["name"], v))

    if broken_rows:
        lines.extend([
            "",
            "## Broken-Build False Positives Observed",
            "",
            "| Repository | Language | Symbol | Kind | Compiler Diagnostic (excerpt) |",
            "|---|---|---|---|---|",
        ])
        for rname, v in broken_rows:
            err = (v.get("compiler_error") or "").replace("\n", " ").replace("|", "\\|")[:140]
            lines.append(
                f"| `{rname}` | `{v['language']}` | `{v['file_path']}::{v['symbol_name']}` | `{v.get('kind', '')}` | `{err}` |"
            )

    lines.append("")
    return "\n".join(lines)


def default_targets() -> List[RepoTarget]:
    bench_root = Path(os.environ.get("BENCH_REPOS_DIR", "/tmp/bench_repos"))
    cargo_cache = Path("/tmp/calib_cargo_target")
    return [
        # Rust — includes GitPulse (closes open `GitPulse: rust` gate)
        RepoTarget(
            name="GitPulse",
            repo_url="https://github.com/bharathvbcr/GitPulse",
            local_path=Path("/app/GitPulse"),
            languages=["rust"],
            check_kind="rust",
            path_prefixes=["crates/waylode-worktree/"],
            check_subdir="crates/waylode-worktree",
            cargo_target_dir=cargo_cache / "waylode-worktree",
        ),
        RepoTarget(
            name="bytes",
            repo_url="https://github.com/tokio-rs/bytes",
            local_path=bench_root / "bytes",
            languages=["rust"],
            check_kind="rust",
            cargo_target_dir=bench_root / "bytes" / "target",
        ),
        RepoTarget(
            name="hyperfine",
            repo_url="https://github.com/sharkdp/hyperfine",
            local_path=bench_root / "hyperfine",
            languages=["rust"],
            check_kind="rust",
            cargo_target_dir=bench_root / "hyperfine" / "target",
        ),
        RepoTarget(
            name="DevCouncil-rust",
            repo_url="https://github.com/bharathvbcr/DevCouncil",
            local_path=REPO_ROOT,
            languages=["rust"],
            check_kind="rust",
            path_prefixes=[
                "rust/devmap-analyze/",
                "rust/devmap-extract/",
                "rust/devmap-resolve/",
                "rust/devmap-query/",
                "rust/devmap-cli/",
            ],
            check_subdir="rust",
            check_args=[
                "-p", "devmap-analyze",
                "-p", "devmap-extract",
                "-p", "devmap-resolve",
                "-p", "devmap-query",
                "-p", "devmap-cli",
            ],
            cargo_target_dir=REPO_ROOT / "rust" / "target",
            max_symbols=25,
        ),
        # Go
        RepoTarget(
            name="testify",
            repo_url="https://github.com/stretchr/testify",
            local_path=bench_root / "testify",
            languages=["go"],
            check_kind="go",
            check_args=["./internal/...", "./assert/...", "./require/...", "./mock/..."],
        ),
        RepoTarget(
            name="cobra",
            repo_url="https://github.com/spf13/cobra",
            local_path=bench_root / "cobra",
            languages=["go"],
            check_kind="go",
        ),
        RepoTarget(
            name="viper",
            repo_url="https://github.com/spf13/viper",
            local_path=bench_root / "viper",
            languages=["go"],
            check_kind="go",
        ),
        RepoTarget(
            name="DevCouncil-go",
            repo_url="https://github.com/bharathvbcr/DevCouncil",
            local_path=REPO_ROOT,
            languages=["go"],
            check_kind="go",
            path_prefixes=["backend/go_orchestrator/cmd/dctestselect/", "backend/go_orchestrator/devcouncil/gitrev/"],
            check_subdir="backend/go_orchestrator",
            check_args=["./cmd/dctestselect/...", "./devcouncil/gitrev/..."],
        ),
        # TypeScript / TSX
        RepoTarget(
            name="jotai",
            repo_url="https://github.com/pmndrs/jotai",
            local_path=bench_root / "jotai",
            languages=["typescript", "tsx"],
            check_kind="ts",
        ),
        RepoTarget(
            name="zustand",
            repo_url="https://github.com/pmndrs/zustand",
            local_path=bench_root / "zustand",
            languages=["typescript", "tsx"],
            check_kind="ts",
        ),
        RepoTarget(
            name="zod",
            repo_url="https://github.com/colinhacks/zod",
            local_path=bench_root / "zod",
            languages=["typescript", "tsx"],
            check_kind="ts",
            path_prefixes=["packages/zod/"],
            check_subdir="packages/zod",
            max_symbols=25,
        ),
    ]


def main() -> int:
    parser = argparse.ArgumentParser(description="Run public compiler-verified dead-symbol calibration.")
    parser.add_argument("--out-dir", type=Path, default=DEFAULT_OUT_DIR)
    parser.add_argument("--only", nargs="*", help="Optional subset of repo names to run.")
    args = parser.parse_args()

    devmap_bin = find_devmap_bin()
    targets = default_targets()
    if args.only:
        want = set(args.only)
        targets = [t for t in targets if t.name in want]

    results = []
    for target in targets:
        if not target.local_path.is_dir():
            print(f"[skip] {target.name}: {target.local_path} not found", file=sys.stderr)
            continue
        results.append(calibrate_repo(target, devmap_bin))

    # Aggregate per language
    lang_agg: Dict[str, Dict[str, Any]] = {}
    for lang in ("go", "rust", "typescript", "tsx"):
        rows = sum(r["languages"].get(lang, {}).get("rows", 0) for r in results)
        verified = sum(r["languages"].get(lang, {}).get("verified_dead", 0) for r in results)
        fp = sum(r["languages"].get(lang, {}).get("false_positive", 0) for r in results)
        rate = round(fp / rows, 4) if rows > 0 else 0.0
        prec = round(verified / rows, 4) if rows > 0 else None
        gate_passed = rows > 0 and (fp * 20 <= rows)
        lang_agg[lang] = {
            "rows": rows,
            "verified_dead": verified,
            "false_positive": fp,
            "breakage_rate": rate,
            "precision": prec,
            "gate_passed": gate_passed,
        }

    report = {
        "schema_version": 1,
        "generated_at": dt.datetime.now(dt.timezone.utc).isoformat(),
        "breakage_gate_max_rate": BREAKAGE_GATE_MAX_RATE,
        "tool_versions": collect_tool_versions(devmap_bin),
        "hardware": collect_hardware_info(),
        "language_summary": lang_agg,
        "repos": results,
    }

    args.out_dir.mkdir(parents=True, exist_ok=True)
    json_path = args.out_dir / "summary.json"
    md_path = args.out_dir / "REPORT.md"
    json_path.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    md_path.write_text(render_markdown(report), encoding="utf-8")
    print(f"\nWrote {json_path} and {md_path}")
    print(json.dumps(lang_agg, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
