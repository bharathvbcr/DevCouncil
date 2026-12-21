"""Sourcegraph/SCIP peer adapter plugin using per-language SCIP indexers and pure-Python decoding."""
from __future__ import annotations

from pathlib import Path
import sys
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

_BENCH_DIR = str(Path(__file__).resolve().parent.parent.parent)
if _BENCH_DIR not in sys.path:
    sys.path.insert(0, _BENCH_DIR)
import scip_oracle  # noqa: E402


def _infer_scip_language(binary: str, root: Path, explicit: str | None = None, def_file: str | None = None) -> str:
    if explicit:
        lang = detect_repo_language(root, explicit=explicit, def_file=def_file)
        if lang == "javascript":
            lang = "typescript"
        if lang in scip_oracle.PINNED_INDEXERS:
            return lang
    bname = Path(binary).name.lower()
    if "rust-analyzer" in bname or "rust" in bname:
        return "rust"
    if "scip-go" in bname:
        return "go"
    if "scip-typescript" in bname or "scip-ts" in bname:
        return "typescript"
    if "scip-python" in bname or "scip-py" in bname:
        return "python"
    detected = detect_repo_language(root, def_file=def_file)
    if detected == "javascript":
        detected = "typescript"
    if detected in scip_oracle.PINNED_INDEXERS:
        return detected
    return "python"


class ScipPlugin(PeerAdapterPlugin):
    name = "scip"
    accuracy_name = "sourcegraph-scip"
    arm = "peer_sourcegraph_scip"
    label = "Sourcegraph/SCIP"
    peer_group = "code_intelligence"
    default_binary = "scip-python"
    aliases = ("scip",)
    version_args = ("--version",)

    def capabilities(self) -> PeerCapabilities:
        return PeerCapabilities(
            cli_search=True,
            cli_callers=True,
            mcp_server=False,
            incremental_edit=False,
            daemon_mode=False,
        )

    def env_overrides(self, state: Path) -> dict[str, str]:
        return {"SCIP_CACHE_DIR": str(state / "scip")}

    def preflight_spec(self, ctx: PeerContext | None = None) -> PreflightSpec:
        binary = ctx.binary if ctx is not None else self.default_binary
        root = ctx.root if ctx is not None else Path(".")
        lang = _infer_scip_language(binary, root, explicit=ctx.language if ctx else None)
        if lang == "rust":
            probes = (HelpProbe(("scip", "--help"), ("--output",), "rust-analyzer scip flags"),)
        elif lang == "go":
            probes = (HelpProbe(("--help",), ("--output",), "scip-go flags"),)
        else:
            probes = (
                HelpProbe(("--help",), ("index",), f"{lang} scip index subcommand"),
                HelpProbe(("index", "--help"), ("--output",), f"{lang} scip index --output flag"),
            )
        return PreflightSpec(version_args=("--version",), help_probes=probes)

    def index_path(self, state: Path) -> Path:
        return state / "index.scip"

    def build_command(self, ctx: PeerContext, *, cold: bool = False) -> CommandSpec:
        lang = _infer_scip_language(ctx.binary, ctx.root, explicit=ctx.language, def_file=ctx.def_file)
        spec = scip_oracle.PINNED_INDEXERS[lang]
        output = str(self.index_path(ctx.state))
        argv = [
            tok.format(binary=ctx.binary, output=output)
            for tok in spec["argv_template"]
        ]
        return CommandSpec(argv=argv, cwd=ctx.root)

    def has_custom_search_pipeline(self) -> bool:
        return True

    def has_custom_callers_pipeline(self) -> bool:
        return True

    def _load_truth(self, ctx: PeerContext) -> dict[str, Any]:
        idx_path = self.index_path(ctx.state)
        if not idx_path.is_file():
            raise FileNotFoundError(f"SCIP index not found at {idx_path}; run build first")
        lang = _infer_scip_language(ctx.binary, ctx.root, explicit=ctx.language, def_file=ctx.def_file)
        index_data = scip_oracle.load_scip_index(idx_path)
        return scip_oracle.extract_caller_truth(index_data, language=lang)

    def execute_search_pipeline(
        self,
        ctx: PeerContext,
        query: str,
        run_step: Callable[[str, list[str], Path, dict[str, str]], dict[str, Any]],
        env: dict[str, str],
    ) -> dict[str, Any]:
        t0 = time.perf_counter()
        truth = self._load_truth(ctx)
        defs = [
            {"file": d["file"], "symbol": d["symbol"]}
            for d in truth.get("definitions", [])
            if d.get("symbol") == query
        ]
        wall_ms = (time.perf_counter() - t0) * 1000.0
        return {
            "ok": True,
            "wall_ms": wall_ms,
            "payload": {"definitions": defs, "truncated": False},
        }

    def execute_callers_pipeline(
        self,
        ctx: PeerContext,
        symbol: str,
        run_step: Callable[[str, list[str], Path, dict[str, str]], dict[str, Any]],
        env: dict[str, str],
    ) -> dict[str, Any]:
        t0 = time.perf_counter()
        truth = self._load_truth(ctx)
        callers = [
            {"file": edge["caller"]["file"], "symbol": edge["caller"]["symbol"]}
            for edge in truth.get("edges", [])
            if edge.get("callee", {}).get("symbol") == symbol
        ]
        wall_ms = (time.perf_counter() - t0) * 1000.0
        return {
            "ok": True,
            "wall_ms": wall_ms,
            "payload": {"callers": callers, "truncated": False},
        }

    def execute_blast_callers(
        self,
        ctx: PeerContext,
        symbol: str,
        def_file: str,
        run_subprocess: Callable[[list[str], Path, dict[str, str], float], Any],
        *,
        timeout: float = 120.0,
    ) -> dict[str, Any]:
        t0 = time.perf_counter()
        try:
            truth = self._load_truth(ctx)
            files = sorted({
                edge["caller"]["file"]
                for edge in truth.get("edges", [])
                if edge.get("callee", {}).get("symbol") == symbol
                and edge["caller"]["file"] != def_file
            })
            return {
                "ok": True,
                "error": None,
                "files": files,
                "wall_s": time.perf_counter() - t0,
            }
        except Exception as exc:
            return {
                "ok": False,
                "error": str(exc)[-300:],
                "files": [],
                "wall_s": time.perf_counter() - t0,
            }


PLUGIN = ScipPlugin()
