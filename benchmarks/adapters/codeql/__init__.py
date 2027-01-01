"""GitHub CodeQL peer adapter plugin with `--language`, checked-in `.ql` queries, and `bqrs decode`."""
from __future__ import annotations

import json
import os
from pathlib import Path
import time
from typing import Any, Callable

from ..base import (
    CommandSpec,
    HelpProbe,
    PeerAdapterPlugin,
    PeerCapabilities,
    PeerContext,
    PreflightSpec,
    detect_repo_language,
)

_QUERIES_DIR = Path(__file__).resolve().parent / "queries"

_CODEQL_LANGUAGE_MAP: dict[str, str] = {
    "python": "python",
    "go": "go",
    "javascript": "javascript-typescript",
    "typescript": "javascript-typescript",
    "rust": "rust",
    "java": "java-kotlin",
    "kotlin": "java-kotlin",
    "c": "cpp",
    "cpp": "cpp",
    "ruby": "ruby",
    "swift": "swift",
}

_QUERY_FAMILY_MAP: dict[str, str] = {
    "python": "python",
    "go": "go",
    "javascript-typescript": "javascript",
    "rust": "rust",
    "java-kotlin": "java-kotlin",
    "cpp": "cpp",
    "swift": "swift",
}


def codeql_language(ctx: PeerContext) -> str:
    lang = detect_repo_language(ctx.root, explicit=ctx.language, def_file=ctx.def_file)
    mapped = _CODEQL_LANGUAGE_MAP.get(lang)
    if mapped is None:
        raise ValueError(f"unsupported CodeQL language: {lang!r}")
    return mapped


def query_file_for(kind: str, lang: str) -> Path:
    """Return the checked-in `.ql` query path for `kind` ('definitions', 'callers', or 'impact') and `lang`."""
    family = _QUERY_FAMILY_MAP.get(lang)
    if family is None:
        raise ValueError(f"unsupported CodeQL query language: {lang!r}")
    path = _QUERIES_DIR / family / f"{kind}.ql"
    if not path.is_file():
        raise FileNotFoundError(f"missing checked-in CodeQL query file: {path}")
    return path


def _normalize_rel_path(raw: str, root: Path | None = None) -> str:
    cleaned = raw.strip().replace("\\", "/")
    if not cleaned:
        return ""
    p = Path(cleaned)
    if p.is_absolute() and root is not None:
        try:
            return p.resolve().relative_to(root.resolve()).as_posix()
        except ValueError:
            return ""
    return cleaned.lstrip("./")


def _filter_bqrs_tuples(
    payload: dict[str, Any],
    *,
    target_symbol: str | None = None,
    def_file: str | None = None,
    root: Path | None = None,
    kind: str = "callers",
) -> list[list[str]]:
    select = payload.get("#select")
    if not isinstance(select, dict) or not isinstance(select.get("tuples"), list):
        raise ValueError("CodeQL bqrs decode JSON missing '#select.tuples'")
    norm_def_file = _normalize_rel_path(def_file, root) if def_file else None
    filtered: list[list[str]] = []
    for tup in select["tuples"]:
        if not isinstance(tup, list) or len(tup) < 2:
            continue
        if len(tup) >= 3 and target_symbol is not None:
            file_path, sym, callee = str(tup[0]), str(tup[1]), str(tup[2])
            if kind in ("callers", "impact"):
                if callee.rsplit("::", 1)[-1].rsplit(".", 1)[-1] == target_symbol:
                    if len(tup) >= 4 and norm_def_file:
                        target_file = _normalize_rel_path(str(tup[3]), root)
                        if target_file and target_file != norm_def_file:
                            continue
                    filtered.append([file_path, sym])
            else:
                if sym.rsplit("::", 1)[-1].rsplit(".", 1)[-1] == target_symbol:
                    filtered.append([file_path, sym])
        else:
            file_path, sym = str(tup[0]), str(tup[1])
            if kind == "definitions" and target_symbol is not None:
                if sym.rsplit("::", 1)[-1].rsplit(".", 1)[-1] == target_symbol:
                    filtered.append([file_path, sym])
            else:
                filtered.append([file_path, sym])
    return filtered


class CodeQLPlugin(PeerAdapterPlugin):
    name = "codeql"
    accuracy_name = "github-codeql"
    arm = "peer_github_codeql"
    label = "GitHub CodeQL"
    peer_group = "code_intelligence"
    default_binary = "codeql"
    aliases = ("codeql",)
    version_args = ("version",)

    def capabilities(self) -> PeerCapabilities:
        return PeerCapabilities(
            cli_search=True,
            cli_callers=True,
            mcp_server=False,
            incremental_edit=False,
            daemon_mode=False,
        )

    def env_overrides(self, state: Path) -> dict[str, str]:
        return {"CODEQL_HOME": str(state / "codeql")}

    def preflight_spec(self, ctx: PeerContext | None = None) -> PreflightSpec:
        return PreflightSpec(
            version_args=("version",),
            help_probes=(
                HelpProbe(("--help",), ("database", "query", "bqrs"), "top-level subcommands"),
                HelpProbe(("database", "create", "--help"), ("--language", "--source-root"), "database create flags"),
                HelpProbe(("query", "run", "--help"), ("--database", "--output"), "query run flags"),
                HelpProbe(("bqrs", "decode", "--help"), ("--format",), "bqrs decode flags"),
            ),
        )

    def db_path(self, state: Path) -> Path:
        return state / "codeql-db"

    def _build_mode_args(self, ctx: PeerContext, lang: str) -> list[str]:
        if lang == "go":
            # Test files are left out of a Go database by default; the truth has them.
            return ["--extractor-option=go.extract_tests=true"]
        if lang in ("java-kotlin", "cpp", "swift"):
            env_key = f"CODEQL_BUILD_COMMAND_{lang.upper().replace('-', '_')}"
            override = (os.environ.get(env_key) or os.environ.get("CODEQL_BUILD_COMMAND") or "").strip()
            if override:
                return ["--build-mode=manual", f"--command={override}"]
            if lang == "swift":
                if (ctx.root / "Package.swift").is_file():
                    return ["--build-mode=manual", "--command=swift build"]
                return ["--build-mode=autobuild"]
            return ["--build-mode=none"]
        return []

    def build_command(self, ctx: PeerContext, *, cold: bool = False) -> CommandSpec:
        lang = codeql_language(ctx)
        return CommandSpec(
            argv=[
                ctx.binary, "database", "create", str(self.db_path(ctx.state)),
                f"--language={lang}",
                "--source-root", str(ctx.root),
                "--overwrite",
                *self._build_mode_args(ctx, lang),
            ],
            cwd=ctx.root,
        )

    def query_run_command(self, ctx: PeerContext, ql_path: Path, bqrs_path: Path) -> CommandSpec:
        return CommandSpec(
            argv=[
                ctx.binary, "query", "run",
                f"--database={self.db_path(ctx.state)}",
                f"--output={bqrs_path}",
                str(ql_path),
            ],
            cwd=ctx.root,
        )

    def bqrs_decode_command(self, ctx: PeerContext, bqrs_path: Path) -> CommandSpec:
        return CommandSpec(
            argv=[
                ctx.binary, "bqrs", "decode",
                "--format=json",
                str(bqrs_path),
            ],
            cwd=ctx.root,
        )

    def has_custom_search_pipeline(self) -> bool:
        return True

    def has_custom_callers_pipeline(self) -> bool:
        return True

    def _run_ql_pipeline(
        self,
        ctx: PeerContext,
        kind: str,
        target_symbol: str,
        run_step: Callable[[str, list[str], Path, dict[str, str]], dict[str, Any]],
        env: dict[str, str],
    ) -> dict[str, Any]:
        lang = codeql_language(ctx)
        ql_path = query_file_for(kind, lang)
        bqrs_dir = ctx.state / "codeql-bqrs"
        bqrs_dir.mkdir(parents=True, exist_ok=True)
        bqrs_path = bqrs_dir / f"{kind}.bqrs"

        run_spec = self.query_run_command(ctx, ql_path, bqrs_path)
        run_rec = run_step(f"codeql-query-{kind}", run_spec.argv, ctx.root, env)
        if not run_rec.get("ok"):
            return {"ok": False, "error": "codeql query run failed", "record": run_rec}

        decode_spec = self.bqrs_decode_command(ctx, bqrs_path)
        decode_rec = run_step(f"codeql-decode-{kind}", decode_spec.argv, ctx.root, env)
        if not decode_rec.get("ok"):
            return {"ok": False, "error": "codeql bqrs decode failed", "record": decode_rec}

        raw_stdout = decode_rec.get("stdout_text")
        if raw_stdout is None and decode_rec.get("stdout_path"):
            raw_stdout = Path(decode_rec["stdout_path"]).read_text(encoding="utf-8", errors="replace")
        decoded = json.loads(raw_stdout or "{}")
        tuples = _filter_bqrs_tuples(decoded, target_symbol=target_symbol, kind=kind)
        return {
            "ok": True,
            "wall_ms": float(run_rec.get("wall_ms", 0.0)) + float(decode_rec.get("wall_ms", 0.0)),
            "payload": {"#select": {"tuples": tuples}},
            "record": decode_rec,
        }

    def execute_search_pipeline(
        self,
        ctx: PeerContext,
        query: str,
        run_step: Callable[[str, list[str], Path, dict[str, str]], dict[str, Any]],
        env: dict[str, str],
    ) -> dict[str, Any]:
        return self._run_ql_pipeline(ctx, "definitions", query, run_step, env)

    def execute_callers_pipeline(
        self,
        ctx: PeerContext,
        symbol: str,
        run_step: Callable[[str, list[str], Path, dict[str, str]], dict[str, Any]],
        env: dict[str, str],
    ) -> dict[str, Any]:
        return self._run_ql_pipeline(ctx, "callers", symbol, run_step, env)

    def execute_blast_callers(
        self,
        ctx: PeerContext,
        symbol: str,
        def_file: str,
        run_subprocess: Callable[[list[str], Path, dict[str, str], float], Any],
        *,
        timeout: float = 120.0,
    ) -> dict[str, Any]:
        lang = codeql_language(ctx)
        ql_path = query_file_for("impact", lang)
        bqrs_dir = ctx.state / "codeql-bqrs"
        bqrs_dir.mkdir(parents=True, exist_ok=True)
        bqrs_path = bqrs_dir / "impact.bqrs"
        env = self.env_overrides(ctx.state)

        t0 = time.perf_counter()
        run_proc = run_subprocess(self.query_run_command(ctx, ql_path, bqrs_path).argv, ctx.root, env, timeout)
        if run_proc.returncode != 0:
            return {
                "ok": False,
                "error": (run_proc.stderr or run_proc.stdout or f"query run exit {run_proc.returncode}").strip()[-300:],
                "files": [],
                "wall_s": time.perf_counter() - t0,
            }
        dec_proc = run_subprocess(self.bqrs_decode_command(ctx, bqrs_path).argv, ctx.root, env, timeout)
        wall = time.perf_counter() - t0
        if dec_proc.returncode != 0:
            return {
                "ok": False,
                "error": (dec_proc.stderr or dec_proc.stdout or f"bqrs decode exit {dec_proc.returncode}").strip()[-300:],
                "files": [],
                "wall_s": wall,
            }
        try:
            decoded = json.loads(dec_proc.stdout)
            tuples = _filter_bqrs_tuples(
                decoded,
                target_symbol=symbol,
                def_file=def_file,
                root=ctx.root,
                kind="impact",
            )
        except (json.JSONDecodeError, ValueError) as exc:
            return {"ok": False, "error": str(exc)[-300:], "files": [], "wall_s": wall}

        norm_def_file = _normalize_rel_path(def_file, ctx.root) if def_file else ""
        files: set[str] = set()
        for tup in tuples:
            rel = _normalize_rel_path(tup[0], ctx.root)
            if rel and rel != norm_def_file:
                files.add(rel)
        return {"ok": True, "error": None, "files": sorted(files), "wall_s": wall}


PLUGIN = CodeQLPlugin()
