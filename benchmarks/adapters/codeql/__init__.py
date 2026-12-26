"""GitHub CodeQL peer adapter plugin with `--language`, checked-in `.ql` queries, and `bqrs decode`."""
from __future__ import annotations

import json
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
}


def codeql_language(ctx: PeerContext) -> str:
    lang = detect_repo_language(ctx.root, explicit=ctx.language, def_file=ctx.def_file)
    return _CODEQL_LANGUAGE_MAP.get(lang, "python")


def query_file_for(kind: str, lang: str) -> Path:
    """Return the checked-in `.ql` query path for `kind` ('definitions' or 'callers') and `lang`."""
    family = _QUERY_FAMILY_MAP.get(lang, "python")
    path = _QUERIES_DIR / family / f"{kind}.ql"
    if not path.is_file():
        raise FileNotFoundError(f"missing checked-in CodeQL query file: {path}")
    return path


def _filter_bqrs_tuples(payload: dict[str, Any], *, target_symbol: str | None = None, kind: str = "callers") -> list[list[str]]:
    select = payload.get("#select")
    if not isinstance(select, dict) or not isinstance(select.get("tuples"), list):
        raise ValueError("CodeQL bqrs decode JSON missing '#select.tuples'")
    filtered: list[list[str]] = []
    for tup in select["tuples"]:
        if not isinstance(tup, list) or len(tup) < 2:
            continue
        if len(tup) >= 3 and target_symbol is not None:
            file_path, sym, callee = str(tup[0]), str(tup[1]), str(tup[2])
            if kind == "callers":
                if callee.rsplit("::", 1)[-1].rsplit(".", 1)[-1] == target_symbol:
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

    def build_command(self, ctx: PeerContext, *, cold: bool = False) -> CommandSpec:
        lang = codeql_language(ctx)
        return CommandSpec(
            argv=[
                ctx.binary, "database", "create", str(self.db_path(ctx.state)),
                f"--language={lang}",
                "--source-root", str(ctx.root),
                "--overwrite",
                # Test files are left out of a Go database by default; the truth has them.
                *(["--extractor-option=go.extract_tests=true"] if lang == "go" else []),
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
        ql_path = query_file_for("callers", lang)
        bqrs_dir = ctx.state / "codeql-bqrs"
        bqrs_dir.mkdir(parents=True, exist_ok=True)
        bqrs_path = bqrs_dir / "callers.bqrs"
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
            tuples = _filter_bqrs_tuples(decoded, target_symbol=symbol, kind="callers")
        except (json.JSONDecodeError, ValueError) as exc:
            return {"ok": False, "error": str(exc)[-300:], "files": [], "wall_s": wall}

        wt_resolved = ctx.root.resolve()
        files: set[str] = set()
        for tup in tuples:
            raw_f = tup[0].strip()
            p = Path(raw_f)
            if p.is_absolute():
                try:
                    rel = p.resolve().relative_to(wt_resolved).as_posix()
                except ValueError:
                    continue
            else:
                rel = raw_f.replace("\\", "/").lstrip("./")
            if rel and rel != def_file:
                files.add(rel)
        return {"ok": True, "error": None, "files": sorted(files), "wall_s": wall}


PLUGIN = CodeQLPlugin()
