#!/usr/bin/env python3
"""Multi-repo blast-radius and regression-suspects accuracy benchmark runner.

Evaluates DevMap (`devmap impact`, `devmap blast`, `devmap suspects` +
`waylode_codeintel_suspects` envelope parity) against strong baselines (`rg`,
LSP `textDocument/references`, and `git blame` recency) on pinned external
non-owner repositories using clean, frozen worktrees with no network access
during measurement.
"""
from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
import zlib
from typing import Callable

sys.path.insert(0, str(Path(__file__).resolve().parent))
sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
from adapters import (
    PeerAdapterPlugin,
    PeerCapabilities,
    PeerContext,
    accuracy_aliases,
    accuracy_registry,
    run_preflight_suite,
)
from lsp_client import query_lsp_references, resolve_lsp_binary

EXCLUDED_OWNER_REPOS = frozenset({"gitpulse", "devcouncil", "manvi", "portfolio-vbcr"})
FATAL_SUSPECT_KINDS = frozenset({"symptom_not_found", "git_unavailable", "graph_empty"})

BLAST_RECALL_THRESHOLD = 0.80
LSP_SKIPPED = "skipped (--skip-lsp)"
BLAST_INCOMPLETE_THRESHOLD = 0.50


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def offline_env() -> dict[str, str]:
    extra_path = "/tmp/lsp-tools/bin:/tmp/lsp-tools/node_modules/.bin"
    return {
        **os.environ,
        "PATH": f"{extra_path}{os.pathsep}{os.environ.get('PATH', '')}",
        "GIT_TERMINAL_PROMPT": "0",
        "GIT_CONFIG_GLOBAL": "/dev/null",
        "GOPROXY": "off",
        "CARGO_NET_OFFLINE": "true",
        "NO_PROXY": "*",
    }


def run_cmd(
    cmd: list[str],
    cwd: Path | None = None,
    timeout: float = 60.0,
    extra_env: dict[str, str] | None = None,
) -> subprocess.CompletedProcess[str]:
    env = offline_env()
    if extra_env:
        # Preserve offline guardrails even if extra_env sets cache/state paths.
        for k, v in extra_env.items():
            if k not in ("GIT_TERMINAL_PROMPT", "GIT_CONFIG_GLOBAL", "GOPROXY", "CARGO_NET_OFFLINE", "NO_PROXY"):
                env[k] = v
    # A file, not a pipe: GitNexus exits before a pipe has taken more than 64 KiB.
    with tempfile.TemporaryFile() as out:
        proc = subprocess.run(
            cmd,
            cwd=str(cwd) if cwd else None,
            stdout=out,
            stderr=subprocess.PIPE,
            env=env,
            timeout=timeout,
        )
        out.seek(0)
        stdout = out.read()
    return subprocess.CompletedProcess(
        cmd, proc.returncode, stdout.decode("utf-8", "replace"), proc.stderr.decode("utf-8", "replace")
    )


def ensure_clean_checkout(worktree: Path, commit: str) -> None:
    run_cmd(["git", "-C", str(worktree), "checkout", "--detach", "--force", commit])
    run_cmd(["git", "-C", str(worktree), "clean", "-fdx"])
    st = run_cmd(["git", "-C", str(worktree), "status", "--porcelain"]).stdout.strip()
    if st:
        raise RuntimeError(f"worktree {worktree} is not clean after checkout {commit}: {st[:200]}")


def compute_prf(predicted: set[str], ground_truth: set[str]) -> dict[str, float | int]:
    tp = len(predicted & ground_truth)
    fp = len(predicted - ground_truth)
    fn = len(ground_truth - predicted)
    precision = tp / (tp + fp) if (tp + fp) > 0 else (1.0 if not ground_truth else 0.0)
    recall = tp / (tp + fn) if (tp + fn) > 0 else 1.0
    f1 = (2 * precision * recall / (precision + recall)) if (precision + recall) > 0 else 0.0
    return {
        "tp": tp,
        "fp": fp,
        "fn": fn,
        "precision": precision,
        "recall": recall,
        "f1": f1,
    }


def _percentile(sorted_vals: list[float], pct: float) -> float:
    if len(sorted_vals) == 1:
        return sorted_vals[0]
    idx = (len(sorted_vals) - 1) * (pct / 100.0)
    lo = int(idx)
    hi = min(lo + 1, len(sorted_vals) - 1)
    frac = idx - lo
    return sorted_vals[lo] + (sorted_vals[hi] - sorted_vals[lo]) * frac


def compute_spread(values: list[float]) -> dict[str, float | None]:
    if not values:
        return {"min": None, "median": None, "max": None, "p90": None}
    s = sorted(float(v) for v in values)
    return {
        "min": round(s[0], 4),
        "median": round(statistics.median(s), 4),
        "max": round(s[-1], 4),
        "p90": round(_percentile(s, 90.0), 4),
    }


def resolve_output_dir(out_arg: Path | None, results_root: Path | None = None) -> Path:
    root = (
        results_root.resolve()
        if results_root is not None
        else (Path(__file__).resolve().parent.parent / "results" / "accuracy").resolve()
    )
    if out_arg is None:
        ts = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ")
        cand = root / f"{ts}-multirepo"
        suffix = 1
        while cand.exists():
            cand = root / f"{ts}-multirepo-{suffix}"
            suffix += 1
        return cand
    out_dir = out_arg.resolve()
    if (out_dir == root or root in out_dir.parents) and (out_dir / "summary.json").exists():
        raise SystemExit(f"refusing to overwrite frozen accuracy result directory: {out_dir}")
    return out_dir


def compute_wall_stats(samples: list[float]) -> dict[str, float | list[float] | None]:
    """Return median wall_s plus per-case wall-time spread statistics."""
    if not samples:
        return {
            "wall_s": None,
            "wall_samples_s": [],
            "wall_min_s": None,
            "wall_median_s": None,
            "wall_max_s": None,
            "wall_iqr_s": None,
        }
    ordered = sorted(float(x) for x in samples)
    med = statistics.median(ordered)
    if len(ordered) == 1:
        iqr = 0.0
    else:
        q1, _, q3 = statistics.quantiles(ordered, n=4, method="inclusive")
        iqr = q3 - q1
    return {
        "wall_s": round(med, 6),
        "wall_samples_s": [round(float(x), 6) for x in samples],
        "wall_min_s": round(ordered[0], 6),
        "wall_median_s": round(med, 6),
        "wall_max_s": round(ordered[-1], 6),
        "wall_iqr_s": round(iqr, 6),
    }


def summarize_wall_spread(walls: list[float]) -> dict[str, float | None]:
    """Summarize wall-time spread (min, median, max, IQR) across an arm."""
    if not walls:
        return {
            "min_wall_s": None,
            "median_wall_s": None,
            "max_wall_s": None,
            "iqr_wall_s": None,
        }
    ordered = sorted(float(w) for w in walls)
    med = statistics.median(ordered)
    if len(ordered) == 1:
        iqr = 0.0
    else:
        q1, _, q3 = statistics.quantiles(ordered, n=4, method="inclusive")
        iqr = q3 - q1
    return {
        "min_wall_s": round(ordered[0], 4),
        "median_wall_s": round(med, 4),
        "max_wall_s": round(ordered[-1], 4),
        "iqr_wall_s": round(iqr, 4),
    }


def _collect_arm_wall_samples(rows: list[dict], arm: str) -> list[float]:
    samples: list[float] = []
    for r in rows:
        arm_data = r[arm]
        raw_samples = arm_data.get("wall_samples_s")
        if isinstance(raw_samples, list) and raw_samples:
            samples.extend(float(x) for x in raw_samples if x is not None)
        elif arm_data.get("wall_s") is not None:
            samples.append(float(arm_data["wall_s"]))
    return samples


def run_repeated(fn, repeats: int) -> dict:
    """Execute a benchmark arm `repeats` times and attach wall-time spread and per-repeat results."""
    result: dict | None = None
    samples: list[float] = []
    repeat_results: list[dict] = []
    for _ in range(repeats):
        res = fn()
        result = res
        repeat_results.append(res)
        if res.get("wall_s") is not None:
            samples.append(float(res["wall_s"]))
    assert result is not None
    return {**result, **compute_wall_stats(samples), "repeat_results": repeat_results}


def _extract_repeat_entries(arm_data: dict) -> list[dict]:
    """Return per-repeat metric dicts for an arm row, falling back to single-repeat top-level fields."""
    rep_metrics = arm_data.get("repeat_metrics")
    if isinstance(rep_metrics, list) and rep_metrics:
        return rep_metrics
    rep_results = arm_data.get("repeat_results")
    if isinstance(rep_results, list) and rep_results:
        first = rep_results[0]
        if isinstance(first, dict) and ("tp" in first or "hit_at_5" in first):
            return rep_results
    return [arm_data]


def aggregate_blast_arm(rows: list[dict], arm: str) -> dict:
    n = len(rows)
    if n == 0:
        return {"cases": 0}
    tp = sum(r[arm]["tp"] for r in rows)
    fp = sum(r[arm]["fp"] for r in rows)
    fn = sum(r[arm]["fn"] for r in rows)
    micro_p = tp / (tp + fp) if (tp + fp) > 0 else 0.0
    micro_r = tp / (tp + fn) if (tp + fn) > 0 else 0.0
    micro_f1 = (2 * micro_p * micro_r / (micro_p + micro_r)) if (micro_p + micro_r) > 0 else 0.0
    macro_p = statistics.mean(r[arm]["precision"] for r in rows)
    macro_r = statistics.mean(r[arm]["recall"] for r in rows)
    macro_f1 = statistics.mean(r[arm]["f1"] for r in rows)
    walls = _collect_arm_wall_samples(rows, arm)

    per_row_repeats = [_extract_repeat_entries(r[arm]) for r in rows]
    num_repeats = max((len(reps) for reps in per_row_repeats), default=1)
    rep_micro_p: list[float] = []
    rep_micro_r: list[float] = []
    rep_macro_p: list[float] = []
    rep_macro_r: list[float] = []
    for k in range(num_repeats):
        k_entries = [reps[min(k, len(reps) - 1)] for reps in per_row_repeats]
        k_tp = sum(e["tp"] for e in k_entries)
        k_fp = sum(e["fp"] for e in k_entries)
        k_fn = sum(e["fn"] for e in k_entries)
        rep_micro_p.append(k_tp / (k_tp + k_fp) if (k_tp + k_fp) > 0 else 0.0)
        rep_micro_r.append(k_tp / (k_tp + k_fn) if (k_tp + k_fn) > 0 else 0.0)
        rep_macro_p.append(statistics.mean(e["precision"] for e in k_entries))
        rep_macro_r.append(statistics.mean(e["recall"] for e in k_entries))

    out: dict = {
        "cases": n,
        "tp": tp,
        "fp": fp,
        "fn": fn,
        "micro_precision": round(micro_p, 4),
        "micro_recall": round(micro_r, 4),
        "micro_f1": round(micro_f1, 4),
        "macro_precision": round(macro_p, 4),
        "macro_recall": round(macro_r, 4),
        "macro_f1": round(macro_f1, 4),
        **summarize_wall_spread(walls),
        "spread": {
            "wall_s": compute_spread(walls),
            "micro_precision": compute_spread(rep_micro_p),
            "micro_recall": compute_spread(rep_micro_r),
            "macro_precision": compute_spread(rep_macro_p),
            "macro_recall": compute_spread(rep_macro_r),
        },
    }
    if arm in ("devmap_impact", "devmap_impact_all", "devmap_impact_legacy"):
        wi = sum(1 for r in rows if r[arm].get("walk_incomplete"))
        unavail = sum(1 for r in rows if r[arm].get("unavailable"))
        trunc = sum(1 for r in rows if r[arm].get("truncated"))
        out["walk_incomplete_count"] = wi
        out["walk_incomplete_rate"] = round(wi / n, 4)
        out["unavailable_count"] = unavail
        out["unavailable_rate"] = round(unavail / n, 4)
        out["truncated_count"] = trunc
    elif arm in ("devmap_blast", "devmap_blast_at"):
        cf = sum(1 for r in rows if r[arm].get("complete") is False)
        wi = sum(1 for r in rows if r[arm].get("walk_incomplete"))
        sc = sum(1 for r in rows if r[arm].get("seeds_capped"))
        cu = sum(1 for r in rows if r[arm].get("change_unattributed"))
        wc = sum(1 for r in rows if r[arm].get("walk_caveats"))
        out["complete_false_count"] = cf
        out["complete_false_rate"] = round(cf / n, 4)
        out["walk_incomplete_count"] = wi
        out["walk_incomplete_rate"] = round(wi / n, 4)
        out["seeds_capped_count"] = sc
        out["seeds_capped_rate"] = round(sc / n, 4)
        out["change_unattributed_count"] = cu
        out["change_unattributed_rate"] = round(cu / n, 4)
        out["walk_caveats_count"] = wc
        out["walk_caveats_rate"] = round(wc / n, 4)
    elif arm == "lsp":
        ok_n = sum(1 for r in rows if r[arm].get("ok"))
        out["lsp_ok_count"] = ok_n
        out["lsp_ok_rate"] = round(ok_n / n, 4)
        out["lsp_skipped_count"] = sum(1 for r in rows if r[arm].get("error") == LSP_SKIPPED)
    elif arm.startswith("peer_"):
        ok_n = sum(1 for r in rows if r[arm].get("ok"))
        out["ok_count"] = ok_n
        out["ok_rate"] = round(ok_n / n, 4)
    return out


def compute_rank_metrics(ranked_commits: list[str], culprit: str) -> dict:
    rank: int | None = None
    for idx, sha in enumerate(ranked_commits, start=1):
        if sha == culprit or sha.startswith(culprit) or culprit.startswith(sha):
            rank = idx
            break
    return {
        "rank": rank,
        "hit_at_1": 1 if rank == 1 else 0,
        "hit_at_5": 1 if (rank is not None and rank <= 5) else 0,
        "rr": (1.0 / rank) if rank is not None else 0.0,
        "candidates": len(ranked_commits),
    }


def aggregate_suspects_arm(rows: list[dict], arm: str) -> dict:
    n = len(rows)
    if n == 0:
        return {"cases": 0}
    hit1 = sum(r[arm]["hit_at_1"] for r in rows)
    hit5 = sum(r[arm]["hit_at_5"] for r in rows)
    mrr = statistics.mean(r[arm]["rr"] for r in rows)
    refusals = sum(1 for r in rows if r[arm].get("refused"))
    incomplete = sum(1 for r in rows if r[arm].get("complete") is False)
    walls = _collect_arm_wall_samples(rows, arm)

    per_row_repeats = [_extract_repeat_entries(r[arm]) for r in rows]
    num_repeats = max((len(reps) for reps in per_row_repeats), default=1)
    rep_hit5: list[float] = []
    for k in range(num_repeats):
        k_entries = [reps[min(k, len(reps) - 1)] for reps in per_row_repeats]
        rep_hit5.append(sum(e["hit_at_5"] for e in k_entries) / n)

    return {
        "cases": n,
        "hit_at_1": round(hit1 / n, 4),
        "hit_at_1_count": hit1,
        "hit_at_5": round(hit5 / n, 4),
        "hit_at_5_count": hit5,
        "mrr": round(mrr, 4),
        "refusal_count": refusals,
        "refusal_rate": round(refusals / n, 4),
        "incomplete_count": incomplete,
        "incomplete_rate": round(incomplete / n, 4),
        **summarize_wall_spread(walls),
        "spread": {
            "wall_s": compute_spread(walls),
            "hit_at_5": compute_spread(rep_hit5),
        },
    }


def evaluate_verdicts(blast_summary: dict, suspects_summary: dict) -> dict:
    impact = blast_summary.get("devmap_impact", {})
    blast = blast_summary.get("devmap_blast", {})
    dm_susp = suspects_summary.get("devmap_suspects", {})
    blame = suspects_summary.get("git_blame_recency", {})

    impact_recall = impact.get("micro_recall", 0.0)
    impact_wi = impact.get("walk_incomplete_rate", 0.0)
    blast_cf = blast.get("complete_false_rate", 0.0)

    blast_reasons: list[str] = []
    if impact_recall < BLAST_RECALL_THRESHOLD:
        blast_reasons.append(
            f"devmap impact micro recall {impact_recall:.1%} < {BLAST_RECALL_THRESHOLD:.0%} threshold"
        )
    if impact_wi > BLAST_INCOMPLETE_THRESHOLD:
        blast_reasons.append(
            f"devmap impact walk_incomplete rate {impact_wi:.1%} > {BLAST_INCOMPLETE_THRESHOLD:.0%} threshold"
        )
    if blast_cf > BLAST_INCOMPLETE_THRESHOLD:
        blast_reasons.append(
            f"devmap blast complete:false rate {blast_cf:.1%} > {BLAST_INCOMPLETE_THRESHOLD:.0%} threshold"
        )

    blast_verdict = "REFUTED" if blast_reasons else "PASSED"

    dm_hit5 = dm_susp.get("hit_at_5", 0.0)
    blame_hit5 = blame.get("hit_at_5", 0.0)
    suspects_reasons: list[str] = []
    if dm_hit5 <= blame_hit5:
        suspects_reasons.append(
            f"devmap suspects Hit@5 ({dm_hit5:.1%}) did not beat git blame recency Hit@5 ({blame_hit5:.1%})"
        )
    suspects_verdict = "REFUTED" if suspects_reasons else "PASSED"

    return {
        "blast_radius": {
            "verdict": blast_verdict,
            "thresholds": {
                "min_recall": BLAST_RECALL_THRESHOLD,
                "max_incomplete_rate": BLAST_INCOMPLETE_THRESHOLD,
            },
            "reasons": blast_reasons,
        },
        "regression_suspects": {
            "verdict": suspects_verdict,
            "criterion": "devmap_suspects.hit_at_5 > git_blame_recency.hit_at_5",
            "reasons": suspects_reasons,
        },
    }


def evaluate_experimental_verdicts(
    suspects_summary: dict,
    suspects_rows: list[dict] | None = None,
) -> dict | None:
    """Evaluate flag-gated experimental arms against the pre-stated hypothesis thresholds."""
    susp_exp = suspects_summary.get("devmap_suspects_exp")
    if not susp_exp:
        return None

    out: dict = {}
    if susp_exp:
        susp_base = suspects_summary.get("devmap_suspects", {})
        blame = suspects_summary.get("git_blame_recency", {})
        hit5 = float(susp_exp.get("hit_at_5", 0.0))
        mrr = float(susp_exp.get("mrr", 0.0))
        med_wall = susp_exp.get("median_wall_s")
        blame_hit5 = float(blame.get("hit_at_5", 0.90))
        ambig_zero_refusals = 0
        if suspects_rows is not None:
            for row in suspects_rows:
                arm = row.get("devmap_suspects_exp") or {}
                if "symptom_ambiguous" in (arm.get("unavailable") or []) and int(arm.get("candidates", 0)) == 0:
                    ambig_zero_refusals += 1
        reasons = []
        if hit5 <= max(0.900, blame_hit5):
            reasons.append(f"hit_at_5 {hit5:.1%} <= {max(0.900, blame_hit5):.1%}")
        if mrr <= 0.660:
            reasons.append(f"mrr {mrr:.3f} <= 0.660")
        if ambig_zero_refusals > 0:
            reasons.append(f"{ambig_zero_refusals} symptom_ambiguous zero-candidate refusal(s)")
        if med_wall is not None and float(med_wall) >= 1.000:
            reasons.append(f"median_wall_s {float(med_wall):.3f}s >= 1.000s")
        verdict = "PASSED" if not reasons else "REFUTED"
        if not reasons:
            decision = "ADOPT"
        elif hit5 <= 0.900:
            decision = "ITERATE" if hit5 > float(susp_base.get("hit_at_5", 0.0)) else "DROP"
        else:
            decision = "ITERATE"
        out["devmap_suspects_exp"] = {
            "flag": "DEVMAP_EXP_SUSPECTS_FUSION=1",
            "verdict": verdict,
            "decision": decision,
            "reasons": reasons,
            "ambiguous_zero_candidate_refusals": ambig_zero_refusals,
            "metrics": {
                "hit_at_1": susp_exp.get("hit_at_1"),
                "hit_at_5": hit5,
                "mrr": mrr,
                "median_wall_s": med_wall,
            },
            "baseline_metrics": {
                "hit_at_1": susp_base.get("hit_at_1"),
                "hit_at_5": susp_base.get("hit_at_5"),
                "mrr": susp_base.get("mrr"),
                "median_wall_s": susp_base.get("median_wall_s"),
            },
        }
    return out


@dataclass(frozen=True)
class PeerBlastAdapter:
    """Plugin-backed offline adapter for evaluating a parity peer on blast-radius cases."""

    name: str
    arm: str
    label: str
    peer_group: str
    default_binary: str
    aliases: tuple[str, ...]
    plugin: PeerAdapterPlugin
    capabilities: PeerCapabilities
    version_args: tuple[str, ...] = ("--version",)

    @classmethod
    def from_plugin(cls, plugin: PeerAdapterPlugin) -> "PeerBlastAdapter":
        return cls(
            name=plugin.accuracy_name,
            arm=plugin.arm,
            label=plugin.label,
            peer_group=plugin.peer_group,
            default_binary=plugin.default_binary,
            aliases=plugin.aliases,
            plugin=plugin,
            capabilities=plugin.capabilities(),
            version_args=plugin.version_args,
        )

    def env_overrides(self, state_dir: Path) -> dict[str, str]:
        return self.plugin.env_overrides(state_dir)

    def build_cmd(
        self,
        binary: Path,
        worktree: Path,
        state_dir: Path,
        project_name: str,
        *,
        language: str | None = None,
        cbm_persistence: bool = True,
    ) -> list[str] | None:
        ctx = PeerContext(
            binary=str(binary),
            root=worktree,
            state=state_dir,
            project=project_name,
            language=language,
            cbm_persistence=cbm_persistence,
        )
        return self.plugin.build(ctx, cold=True)

    def query_cmd(
        self,
        binary: Path,
        worktree: Path,
        state_dir: Path,
        project_name: str,
        symbol: str,
        def_file: str,
        *,
        language: str | None = None,
        depth: int = 3,
    ) -> list[str] | None:
        ctx = PeerContext(
            binary=str(binary),
            root=worktree,
            state=state_dir,
            project=project_name,
            language=language,
            def_file=def_file,
        )
        return self.plugin.impact(ctx, symbol, depth=depth)


def _build_peer_adapter_registry() -> dict[str, PeerBlastAdapter]:
    return {
        name: PeerBlastAdapter.from_plugin(plugin)
        for name, plugin in accuracy_registry().items()
    }


PEER_ADAPTER_REGISTRY: dict[str, PeerBlastAdapter] = _build_peer_adapter_registry()
PEER_ADAPTER_ALIASES: dict[str, str] = accuracy_aliases()


def parse_peer_adapters(raw_specs: list[str] | None) -> list[tuple[PeerBlastAdapter, Path]]:
    """Parse --peer-adapters specs ('name' or 'name=/path/to/bin', comma-separated or repeated)."""
    if not raw_specs:
        return []
    resolved: list[tuple[PeerBlastAdapter, Path]] = []
    seen: set[str] = set()
    tokens: list[str] = []
    for item in raw_specs:
        for part in item.split(","):
            tok = part.strip()
            if tok:
                tokens.append(tok)

    for token in tokens:
        if "=" not in token and token.lower() in {"local", "local_graph"}:
            for canonical, adapter in PEER_ADAPTER_REGISTRY.items():
                if adapter.peer_group != "local_graph" or canonical in seen:
                    continue
                found = shutil.which(adapter.default_binary)
                if found:
                    seen.add(canonical)
                    resolved.append((adapter, Path(found).resolve()))
            continue

        if "=" in token:
            raw_name, raw_path = token.split("=", 1)
            raw_name = raw_name.strip()
            raw_path = raw_path.strip()
        else:
            raw_name, raw_path = token, ""

        canonical = PEER_ADAPTER_ALIASES.get(raw_name.lower())
        if canonical is None:
            valid = ", ".join(sorted(PEER_ADAPTER_REGISTRY))
            raise SystemExit(f"unknown peer adapter: {raw_name!r} (valid: {valid})")
        if canonical in seen:
            raise SystemExit(f"duplicate peer adapter specified: {canonical!r}")
        seen.add(canonical)
        adapter = PEER_ADAPTER_REGISTRY[canonical]

        if raw_path:
            bin_path = Path(raw_path).resolve()
            if not bin_path.is_file():
                raise SystemExit(f"peer adapter binary not found for {canonical}: {bin_path}")
        else:
            found = shutil.which(adapter.default_binary)
            if not found:
                raise SystemExit(f"peer adapter binary not found on PATH for {canonical}: {adapter.default_binary}")
            bin_path = Path(found).resolve()
        resolved.append((adapter, bin_path))
    return resolved


def probe_binary_version(binary: Path, version_args: tuple[str, ...] = ("--version",)) -> str:
    """Best-effort offline version banner probe for manifest provenance."""
    try:
        proc = run_cmd([str(binary), *version_args], timeout=5.0)
        text = (proc.stdout or proc.stderr or "").strip()
        if text:
            return text.splitlines()[0].strip()[:200]
    except (OSError, subprocess.SubprocessError):
        pass
    return "unknown"


def _normalize_peer_path(raw_path: str, worktree: Path) -> str | None:
    cleaned = raw_path.strip()
    if not cleaned:
        return None
    # Strip trailing :line or :line:col suffixes if present
    cleaned = re.sub(r":\d+(?::\d+)?$", "", cleaned)
    p = Path(cleaned)
    wt_resolved = worktree.resolve()
    if p.is_absolute():
        try:
            rel = p.resolve().relative_to(wt_resolved).as_posix()
        except ValueError:
            return None
    else:
        rel = cleaned.replace("\\", "/").lstrip("./")
    if not rel or rel.startswith("../") or rel == "..":
        return None
    return rel


def _collect_paths_from_json(obj: object, out: set[str], worktree: Path) -> None:
    if isinstance(obj, list):
        for item in obj:
            if isinstance(item, str):
                norm = _normalize_peer_path(item, worktree)
                if norm:
                    out.add(norm)
            else:
                _collect_paths_from_json(item, out, worktree)
    elif isinstance(obj, dict):
        for key in ("file", "file_path", "source_file", "filepath", "path", "caller_file"):
            val = obj.get(key)
            if isinstance(val, str):
                norm = _normalize_peer_path(val, worktree)
                if norm:
                    out.add(norm)
        for key in (
            "files",
            "callers",
            "results",
            "items",
            "matches",
            "nodes",
            "edges",
            "impacted",
            "affected",
            "inbound",
            "call_chain",
            "paths",
            "groups",
            "data",
        ):
            if key in obj:
                _collect_paths_from_json(obj[key], out, worktree)


def extract_peer_caller_files(stdout: str, worktree: Path, def_file: str) -> list[str]:
    """Extract normalized repo-relative caller file paths from peer JSON or text output."""
    text = stdout.strip()
    if not text:
        return []
    candidates: set[str] = set()
    parsed_json = False
    try:
        payload = json.loads(text)
        _collect_paths_from_json(payload, candidates, worktree)
        parsed_json = True
    except json.JSONDecodeError:
        pass

    if not parsed_json:
        for line in text.splitlines():
            stripped = line.strip()
            if not stripped:
                continue
            for raw_tok in stripped.split():
                tok = raw_tok.strip("()[]{},;'\"<>")
                if not tok:
                    continue
                norm = _normalize_peer_path(tok, worktree)
                if norm and (worktree / norm).is_file():
                    candidates.add(norm)

    return sorted(f for f in candidates if f != def_file)


def _maps_impact(adapter: PeerBlastAdapter) -> bool:
    return type(adapter.plugin).impact_files is not PeerAdapterPlugin.impact_files


def run_peer_lifecycle(
    adapter: PeerBlastAdapter, binary: Path, worktree: Path, state_dir: Path, project_name: str, phase: str
) -> None:
    """Start or stop the resident daemon a peer documents for CLI use."""
    ctx = PeerContext(binary=str(binary), root=worktree, state=state_dir, project=project_name)
    for spec in getattr(adapter.plugin, f"{phase}_commands")(ctx):
        try:
            run_cmd(spec.argv, cwd=worktree, timeout=60.0, extra_env=adapter.env_overrides(state_dir))
        except subprocess.TimeoutExpired:
            pass
    ready = adapter.plugin.ready_command(ctx) if phase == "start" else None
    deadline = time.monotonic() + 60
    while ready is not None and time.monotonic() < deadline:
        if run_cmd(ready.argv, cwd=worktree, extra_env=adapter.env_overrides(state_dir)).returncode == 0:
            break
        time.sleep(0.5)


def run_peer_blast_adapter(
    adapter: PeerBlastAdapter,
    binary: Path,
    worktree: Path,
    state_dir: Path,
    project_name: str,
    symbol: str,
    def_file: str,
    *,
    language: str | None = None,
    timeout: float = 120.0,
) -> dict:
    """Execute one peer adapter caller/blast query inside offline_env()."""
    state_dir.mkdir(parents=True, exist_ok=True)
    ctx = PeerContext(
        binary=str(binary),
        root=worktree,
        state=state_dir,
        project=project_name,
        language=language,
        def_file=def_file,
    )

    def _run_subproc(argv: list[str], cwd: Path, extra_env: dict[str, str], step_timeout: float):
        return run_cmd(argv, cwd=cwd, timeout=step_timeout, extra_env=extra_env)

    try:
        custom_result = adapter.plugin.execute_blast_callers(
            ctx, symbol, def_file, _run_subproc, timeout=timeout
        )
    except subprocess.TimeoutExpired:
        return {
            "ok": False,
            "error": f"timeout after {timeout}s",
            "files": [],
            "wall_s": timeout,
        }
    if custom_result is not None:
        return custom_result

    extra_env = adapter.env_overrides(state_dir)
    tracked = run_cmd(["git", "ls-files"], cwd=worktree).stdout.splitlines()
    seconds = 0.0
    asked: list[list[str]] = []

    def ask(name: str, file: str) -> tuple[set[str] | None, object, str | None]:
        """Files one question names, the parsed answer, and why there are none."""
        nonlocal seconds
        cmd = adapter.query_cmd(binary, worktree, state_dir, project_name, name, file, language=language)
        if cmd is None:
            return None, None, "unsupported"
        if cmd in asked:
            return None, None, None
        asked.append(cmd)
        t0 = time.perf_counter()
        try:
            proc = run_cmd(cmd, cwd=worktree, timeout=max(timeout - seconds, 0.1), extra_env=extra_env)
        finally:
            seconds += time.perf_counter() - t0
        # Graphify lists the definitions it cannot choose between on stderr, with exit 3.
        text = proc.stdout if proc.stdout.strip() else proc.stderr
        try:
            payload = json.loads(text)
        except ValueError:
            payload = {"native_text": text}
        if proc.returncode != 0:
            return None, payload, (proc.stdout.strip() or proc.stderr.strip() or f"exit {proc.returncode}")[-300:]
        if not _maps_impact(adapter):
            return set(extract_peer_caller_files(proc.stdout, worktree, def_file)), payload, None
        try:
            return adapter.plugin.impact_files(payload, tracked, worktree), payload, None
        except (ValueError, KeyError, TypeError, AttributeError) as exc:
            return None, payload, f"unrecognized impact output: {exc!r}"[-300:]

    # DevMap is asked about every definition of the name in the file, and about the bare
    # name when that finds none. A peer that answers "ambiguous" or "not found" gets both.
    files, error = None, None
    try:
        for file in (def_file, ""):
            files, payload, why = ask(symbol, file)
            if files is not None:
                break
            if why == "unsupported":
                return {
                    "ok": False,
                    "supported": False,
                    "error": f"{adapter.name} does not support callers/impact queries",
                    "files": [],
                    "wall_s": 0.0,
                }
            error = error or why
            offered = adapter.plugin.impact_candidates(payload, symbol) if isinstance(payload, dict) else []
            ids = [i for f, i in offered if f == def_file or re.fullmatch(r"L\d+", f)] or [i for _, i in offered]
            answers = [ask(i, "") for i in ids]
            if answers and all(found is not None for found, _, _ in answers):
                files = set().union(*(found for found, _, _ in answers))
                break
            error = next((why for found, _, why in answers if found is None and why), error)
    except subprocess.TimeoutExpired:
        files, error = None, f"timeout after {timeout}s"
    return {
        "ok": files is not None,
        "error": None if files is not None else error,
        "files": sorted(f for f in files or () if f != def_file),
        "questions": len(asked),
        "wall_s": seconds,
    }


def run_rg_baseline(worktree: Path, symbol: str, def_file: str, extensions: list[str], rg_bin: str) -> dict:
    t0 = time.perf_counter()
    cmd = [rg_bin, "--files-with-matches", "--fixed-strings", "--word-regexp", symbol, "."]
    proc = run_cmd(cmd, cwd=worktree)
    wall = time.perf_counter() - t0
    files: set[str] = set()
    if proc.returncode == 0:
        for line in proc.stdout.splitlines():
            rel = line.strip().lstrip("./")
            if rel and rel != def_file and any(rel.endswith(ext) for ext in extensions):
                files.add(rel)
    return {"files": sorted(files), "wall_s": wall}


def _parse_impact_output(data: dict, def_file: str, query: str, wall: float) -> dict:
    files: set[str] = set()
    for item in data.get("items") or []:
        sf = item.get("source_file")
        if sf and sf != def_file:
            files.add(sf)
    namesake_obj = data.get("unresolved_namesakes") or {}
    namesake_sites = namesake_obj.get("sites") or []
    namesake_files: set[str] = set()
    namesake_classifications: dict[str, int] = {}
    namesake_sample_sites: list[dict] = []
    for site in namesake_sites:
        if not isinstance(site, dict):
            continue
        sf = site.get("source_file")
        if sf and sf != def_file:
            namesake_files.add(sf)
        cls = str(site.get("classification") or "unknown")
        namesake_classifications[cls] = namesake_classifications.get(cls, 0) + 1
        if len(namesake_sample_sites) < 5:
            namesake_sample_sites.append({
                "source_file": sf,
                "callee_name": site.get("callee_name"),
                "receiver": site.get("receiver"),
                "classification": cls,
            })
    wi = bool(data.get("walk_incomplete"))
    unavail = data.get("resolution") != "Available"
    trunc = bool(data.get("truncated"))
    return {
        "query": query,
        "files": sorted(files),
        "namesake_files": sorted(namesake_files),
        "files_with_namesakes": sorted(files | namesake_files),
        "namesake_sites_count": len(namesake_sites) + int(namesake_obj.get("sites_omitted") or 0),
        "namesake_classifications": namesake_classifications,
        "namesake_sample_sites": namesake_sample_sites,
        "items": len(data.get("items") or []),
        "walk_incomplete": wi,
        "walk_incomplete_reason": data.get("walk_incomplete"),
        "unavailable": unavail,
        "truncated": trunc,
        "wall_s": wall,
    }


# Reports of earlier runs are frozen without it.
TRUTH_NOTE = (
    "The truth is every other source file whose edited lines in the same commit mention the changed name. "
    "It is selected by name, so it favours `rg`, can include another definition of that name, and misses "
    "affected files the commit did not edit. Read precision as a lower bound."
)

# The largest it accepts.
IMPACT_BUDGET_ALL = 100_000


def _invoke_impact(devmap_bin: Path, db: Path, worktree: Path, query: str, budget: int | None = None) -> tuple[int, dict]:
    proc = run_cmd(
        [str(devmap_bin), "--db", str(db), "--root", str(worktree), "--json", "--progress", "never", "impact", query,
         *(["--budget", str(budget)] if budget else [])],
    )
    data = {}
    if proc.returncode == 0 and proc.stdout.strip():
        try:
            data = json.loads(proc.stdout)
        except json.JSONDecodeError:
            data = {}
    return proc.returncode, data


def run_devmap_impact(
    devmap_bin: Path,
    db: Path,
    worktree: Path,
    symbol: str,
    def_file: str,
    *,
    qualified_first: bool = True,
    budget: int | None = None,
) -> dict:
    t0 = time.perf_counter()
    if qualified_first and def_file:
        primary = f"{def_file}::{symbol}"
        fallback = symbol
    else:
        primary = symbol
        fallback = f"{def_file}::{symbol}" if def_file else None

    query = primary
    rc, data = _invoke_impact(devmap_bin, db, worktree, primary, budget)
    if (rc != 0 or data.get("resolution") != "Available") and fallback:
        rc2, data2 = _invoke_impact(devmap_bin, db, worktree, fallback, budget)
        if rc2 == 0 and data2.get("resolution") == "Available":
            data = data2
            query = fallback
    wall = time.perf_counter() - t0
    return _parse_impact_output(data, def_file, query, wall)


def _parse_blast_output(data: dict, def_file: str, wall: float) -> dict:
    unavail_kinds = [u.get("kind", "") for u in (data.get("unavailable") or []) if isinstance(u, dict)]
    caveat_kinds = [c.get("kind", "") for c in (data.get("walk_caveats") or []) if isinstance(c, dict)]
    files: set[str] = set()
    for sym in data.get("impacted") or []:
        fp = sym.get("file_path")
        if fp and fp != def_file:
            files.add(fp)
    for fobj in data.get("files") or []:
        fp = fobj.get("path")
        if fp and fp != def_file and not fobj.get("changed", False):
            files.add(fp)
    seeded_caller_files: set[str] = set()
    for seed in data.get("seeds") or []:
        fp = seed.get("file_path")
        if fp and fp != def_file:
            seeded_caller_files.add(fp)
    complete = data.get("complete")
    walk_inc = any(k in ("impact_incomplete", "walk_incomplete", "affected_tests_incomplete") for k in unavail_kinds)
    return {
        "files": sorted(files),
        "seeded_caller_files": sorted(seeded_caller_files),
        "complete": bool(complete) if complete is not None else False,
        "walk_incomplete": walk_inc,
        "seeds_capped": "seeds_capped" in unavail_kinds,
        "change_unattributed": "change_unattributed" in unavail_kinds,
        "unavailable": sorted(set(unavail_kinds)),
        "walk_caveats": sorted(set(caveat_kinds)),
        "seeds": len(data.get("seeds") or []),
        "wall_s": wall,
    }


def run_devmap_blast(devmap_bin: Path, db: Path, worktree: Path, parent_commit: str, def_file: str) -> dict:
    t0 = time.perf_counter()
    proc = run_cmd(
        [str(devmap_bin), "--db", str(db), "--root", str(worktree), "--json", "--progress", "never",
         "blast", "--since", parent_commit],
    )
    wall = time.perf_counter() - t0
    data = {}
    if proc.returncode == 0 and proc.stdout.strip():
        try:
            data = json.loads(proc.stdout)
        except json.JSONDecodeError:
            data = {}
    return _parse_blast_output(data, def_file, wall)


def run_devmap_blast_at(devmap_bin: Path, db: Path, worktree: Path, def_file: str, def_line: int) -> dict:
    """Run `devmap blast --at <def_file>:<def_line>` on the pre-change parent commit
    so caller files edited in the breaking commit are not double-penalized as seeds.
    """
    t0 = time.perf_counter()
    proc = run_cmd(
        [str(devmap_bin), "--db", str(db), "--root", str(worktree), "--json", "--progress", "never",
         "blast", "--at", f"{def_file}:{def_line}"],
    )
    wall = time.perf_counter() - t0
    data = {}
    if proc.returncode == 0 and proc.stdout.strip():
        try:
            data = json.loads(proc.stdout)
        except json.JSONDecodeError:
            data = {}
    return _parse_blast_output(data, def_file, wall)


def run_devmap_suspects(
    devmap_bin: Path,
    db: Path,
    worktree: Path,
    symptom_symbol: str,
    symptom_file: str,
    since_commit: str,
    *,
    extra_env: dict[str, str] | None = None,
) -> dict:
    t0 = time.perf_counter()
    primary = f"{symptom_file}::{symptom_symbol}" if symptom_file else symptom_symbol
    fallback = symptom_symbol if symptom_file else None
    query = primary
    proc = run_cmd(
        [str(devmap_bin), "--db", str(db), "--root", str(worktree), "--json", "--progress", "never",
         "suspects", query, "--since", since_commit],
        extra_env=extra_env,
    )
    data = {}
    if proc.returncode == 0 and proc.stdout.strip():
        try:
            data = json.loads(proc.stdout)
        except json.JSONDecodeError:
            data = {}
    unavail_kinds = [u.get("kind", "") for u in (data.get("unavailable") or []) if isinstance(u, dict)]
    if ("symptom_not_found" in unavail_kinds or "symptom_ambiguous" in unavail_kinds) and fallback:
        proc2 = run_cmd(
            [str(devmap_bin), "--db", str(db), "--root", str(worktree), "--json", "--progress", "never",
             "suspects", fallback, "--since", since_commit],
            extra_env=extra_env,
        )
        if proc2.returncode == 0 and proc2.stdout.strip():
            try:
                data2 = json.loads(proc2.stdout)
                u2 = [u.get("kind", "") for u in (data2.get("unavailable") or []) if isinstance(u, dict)]
                if "symptom_not_found" not in u2 and (
                    "symptom_ambiguous" not in u2 or "symptom_not_found" in unavail_kinds
                ):
                    data = data2
                    unavail_kinds = u2
                    query = fallback
            except json.JSONDecodeError:
                pass
    wall = time.perf_counter() - t0

    ranked = [s["commit"] for s in (data.get("suspects") or []) if "commit" in s]
    fatal_refusal = any(k in FATAL_SUSPECT_KINDS for k in unavail_kinds) or proc.returncode != 0
    return {
        "query": query,
        "ranked_commits": ranked,
        "complete": bool(data.get("complete", False)),
        "refused": fatal_refusal,
        "waylode_available": not fatal_refusal,
        "waylode_walk_incomplete": (not fatal_refusal) and bool(unavail_kinds),
        "unavailable": sorted(set(unavail_kinds)),
        "cone_size": int(data.get("cone_size", 0)),
        "blamed_symbols": int(data.get("blamed_symbols", 0)),
        "wall_s": wall,
    }


def run_git_blame_recency(worktree: Path, symptom_file: str, since_commit: str, until_commit: str) -> dict:
    """Rank commits that own lines in symptom_file at until_commit (restricted to since..until)
    by committer timestamp descending (most recent first).
    """
    t0 = time.perf_counter()
    rev_proc = run_cmd(["git", "-C", str(worktree), "rev-list", f"{since_commit}..{until_commit}"])
    in_window = set(rev_proc.stdout.splitlines())
    blame_proc = run_cmd(
        ["git", "-C", str(worktree), "blame", "--porcelain", until_commit, "--", symptom_file]
    )
    wall = time.perf_counter() - t0
    if blame_proc.returncode != 0:
        return {"ranked_commits": [], "refused": True, "complete": False, "wall_s": wall}

    commit_times: dict[str, int] = {}
    cur_sha: str | None = None
    for line in blame_proc.stdout.splitlines():
        parts = line.split()
        if len(parts) >= 3 and len(parts[0]) == 40 and all(c in "0123456789abcdef" for c in parts[0]):
            cur_sha = parts[0]
        elif cur_sha and line.startswith("committer-time "):
            try:
                ts = int(line.split()[1])
                if cur_sha in in_window:
                    commit_times[cur_sha] = max(commit_times.get(cur_sha, -1), ts)
            except ValueError:
                pass

    # Deterministic tie-break by SHA descending after timestamp descending
    ranked = [sha for sha, _ in sorted(commit_times.items(), key=lambda kv: (-kv[1], kv[0]))]
    return {
        "ranked_commits": ranked,
        "refused": False,
        "complete": True,
        "wall_s": wall,
    }


def lsp_not_run(aggregate: dict) -> bool:
    """Whether every LSP query was skipped, so its zero scores measure nothing."""
    skipped = aggregate.get("lsp_skipped_count", 0)
    return skipped > 0 and skipped == aggregate["cases"]


def render_report(summary: dict) -> str:
    prov = summary["provenance"]
    blast = summary["blast_radius"]
    susp = summary["regression_suspects"]
    verdicts = summary["verdicts"]

    lines: list[str] = [
        f"# Multi-Repo Blast-Radius & Regression-Suspects Accuracy Report ({summary['run_id']})",
        "",
        "## 1. Executive Verdicts",
        "",
        f"- **Blast-radius suite ({blast['cases']} breaking PRs across {len(prov['repositories'])} external repos):** **{verdicts['blast_radius']['verdict']}**",
    ]
    for r in verdicts["blast_radius"]["reasons"]:
        lines.append(f"  - Refutation trigger: {r}")
    if not verdicts["blast_radius"]["reasons"]:
        lines.append("  - Passed all stated thresholds (recall >= 80%, incomplete rate <= 50%).")

    lines.append(
        f"- **Regression-suspects suite ({susp['cases']} `git bisect`-verified regressions across {len(prov['repositories'])} external repos):** **{verdicts['regression_suspects']['verdict']}**"
    )
    for r in verdicts["regression_suspects"]["reasons"]:
        lines.append(f"  - Refutation trigger: {r}")
    if not verdicts["regression_suspects"]["reasons"]:
        lines.append("  - Passed: `devmap suspects` beat `git blame` recency on Hit@5.")

    exp_verdicts = summary.get("experimental_verdicts") or {}
    if exp_verdicts:
        lines.extend([
            "",
            "### Flag-Gated Experimental Study Verdicts",
            "",
        ])
        if "devmap_impact_exp" in exp_verdicts:
            ev = exp_verdicts["devmap_impact_exp"]
            em = ev["metrics"]
            lines.append(
                f"- **`devmap impact` (`{ev['flag']}`):** **{ev['verdict']}** — Decision: **{ev['decision']}** "
                f"(micro recall `{em['micro_recall']:.1%}`, micro precision `{em['micro_precision']:.1%}`, "
                f"`walk_incomplete` `{em['walk_incomplete_rate']:.1%}`, median wall `{em['median_wall_s']:.3f}s`)"
            )
            for reason in ev.get("reasons") or []:
                lines.append(f"  - Trigger: {reason}")
        if "devmap_suspects_exp" in exp_verdicts:
            ev = exp_verdicts["devmap_suspects_exp"]
            em = ev["metrics"]
            lines.append(
                f"- **`devmap suspects` (`{ev['flag']}`):** **{ev['verdict']}** — Decision: **{ev['decision']}** "
                f"(Hit@1 `{em['hit_at_1']:.1%}`, Hit@5 `{em['hit_at_5']:.1%}`, MRR `{em['mrr']:.3f}`, "
                f"`symptom_ambiguous` zero-candidate refusals `{ev['ambiguous_zero_candidate_refusals']}`, "
                f"median wall `{em['median_wall_s']:.3f}s`)"
            )
            for reason in ev.get("reasons") or []:
                lines.append(f"  - Trigger: {reason}")

    lines.extend([
        "",
        "## 2. Blast-Radius Accuracy (DevMap vs `rg` and LSP)",
        "",
        *([TRUTH_NOTE, ""] if "devmap_impact_all" in blast["overall"] else []),
        "| Arm | Cases | Micro Precision | Micro Recall | Micro F1 | Macro Recall | `walk_incomplete` | `complete: false` | `seeds_capped` | `change_unattributed` | Median Wall (s) | Wall Spread (min / IQR / max) |",
        "|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|",
    ])
    arm_rows: list[tuple[str, str]] = [
        ("`devmap impact` (qualified-first)", "devmap_impact"),
        ("`devmap impact` (legacy bare-first)", "devmap_impact_legacy"),
        ("`devmap impact` (+ `unresolved_namesakes`)", "devmap_impact_with_namesakes"),
        ("`devmap blast` (`--since parent`)", "devmap_blast"),
        ("`devmap blast` (`--at def_file:line`)", "devmap_blast_at"),
        ("`rg` (literal)", "rg"),
        ("LSP (`references`)", "lsp"),
    ]
    if "devmap_impact_all" in blast["overall"]:
        arm_rows.insert(1, (f"`devmap impact` (`--budget {IMPACT_BUDGET_ALL}`, as peers are asked)", "devmap_impact_all"))
    if "devmap_impact_exp" in exp_verdicts:
        # Only the 20261222 run has this arm; its flag was dropped afterwards.
        flag = exp_verdicts["devmap_impact_exp"]["flag"]
        arm_rows.insert(1, (f"`devmap impact` (`{flag}`)", "devmap_impact_exp"))
    peer_arms_in_summary: list[tuple[str, str]] = []
    for arm_key in sorted(blast["overall"].keys()):
        if arm_key.startswith("peer_"):
            adapter_match = next((a for a in PEER_ADAPTER_REGISTRY.values() if a.arm == arm_key), None)
            label = f"{adapter_match.label} (`{adapter_match.name}`)" if adapter_match else f"`{arm_key}`"
            arm_rows.append((label, arm_key))
            peer_arms_in_summary.append((label, arm_key))

    for label, key in arm_rows:
        m = blast["overall"].get(key)
        if not m:
            continue
        if lsp_not_run(m):
            lines.append(f"| {label} | not run |" + " — |" * 10)
            continue
        wi = f"{m['walk_incomplete_rate']:.1%} ({m['walk_incomplete_count']})" if "walk_incomplete_rate" in m else "—"
        cf = f"{m['complete_false_rate']:.1%} ({m['complete_false_count']})" if "complete_false_rate" in m else "—"
        sc = f"{m['seeds_capped_rate']:.1%} ({m['seeds_capped_count']})" if "seeds_capped_rate" in m else "—"
        cu = f"{m['change_unattributed_rate']:.1%} ({m['change_unattributed_count']})" if "change_unattributed_rate" in m else "—"
        med_wall = f"{m['median_wall_s']:.3f}" if m.get("median_wall_s") is not None else "—"
        if m.get("min_wall_s") is not None and m.get("iqr_wall_s") is not None and m.get("max_wall_s") is not None:
            spread_wall = f"{m['min_wall_s']:.3f} / {m['iqr_wall_s']:.3f} / {m['max_wall_s']:.3f}"
        else:
            spread_wall = "—"
        lines.append(
            f"| {label} | {m['cases']} | {m['micro_precision']:.1%} | {m['micro_recall']:.1%} | {m['micro_f1']:.1%} | "
            f"{m['macro_recall']:.1%} | {wi} | {cf} | {sc} | {cu} | {med_wall} | {spread_wall} |"
        )

    lines.extend([
        "",
        "### Per-Repository Blast-Radius Breakdown",
        "",
        "| Repo (Language) | Cases | `devmap impact` (qual / legacy / +namesakes) | `devmap blast` Recall / `complete:false` / `change_unattributed` | `devmap blast --at` Recall / `complete:false` | `rg` Recall / Prec | LSP Recall / Prec (ok%) |",
        "|---|---:|---|---|---|---|---|",
    ])
    for repo_meta in prov["repositories"]:
        rname = repo_meta["name"]
        rm = blast["by_repo"].get(rname, {})
        if not rm or rm.get("devmap_impact", {}).get("cases", 0) == 0:
            continue
        di = rm["devmap_impact"]
        di_leg = rm.get("devmap_impact_legacy", di)
        di_ns = rm.get("devmap_impact_with_namesakes", di)
        db = rm["devmap_blast"]
        db_at = rm.get("devmap_blast_at", db)
        rgm = rm["rg"]
        lspm = rm["lsp"]
        lsp_cell = (
            "not run"
            if lsp_not_run(lspm)
            else f"{lspm['micro_recall']:.1%} / {lspm['micro_precision']:.1%} ({lspm['lsp_ok_rate']:.0%})"
        )
        lines.append(
            f"| `{repo_meta['repo']}` ({repo_meta['language']}) | {di['cases']} | "
            f"{di['micro_recall']:.1%} / {di_leg['micro_recall']:.1%} / {di_ns['micro_recall']:.1%} | "
            f"{db['micro_recall']:.1%} / {db['complete_false_rate']:.1%} / {db['change_unattributed_rate']:.1%} | "
            f"{db_at['micro_recall']:.1%} / {db_at['complete_false_rate']:.1%} | "
            f"{rgm['micro_recall']:.1%} / {rgm['micro_precision']:.1%} | "
            f"{lsp_cell} |"
        )

    if peer_arms_in_summary:
        lines.extend([
            "",
            "### Peer Adapter Blast-Radius Breakdown",
            "",
            "| Repo (Language) | " + " | ".join(f"{lbl} Recall / Prec (ok%)" for lbl, _ in peer_arms_in_summary) + " |",
            "|---|" + "|".join("---" for _ in peer_arms_in_summary) + "|",
        ])
        for repo_meta in prov["repositories"]:
            rname = repo_meta["name"]
            rm = blast["by_repo"].get(rname, {})
            if not rm or rm.get("devmap_impact", {}).get("cases", 0) == 0:
                continue
            cols = []
            for _, arm_key in peer_arms_in_summary:
                pm = rm.get(arm_key)
                if pm and pm.get("cases", 0) > 0:
                    cols.append(f"{pm['micro_recall']:.1%} / {pm['micro_precision']:.1%} ({pm.get('ok_rate', 0.0):.0%})")
                else:
                    cols.append("—")
            lines.append(f"| `{repo_meta['repo']}` ({repo_meta['language']}) | " + " | ".join(cols) + " |")

    lines.extend([
        "",
        "## 3. Regression-Suspects Accuracy (DevMap vs `git blame` Recency)",
        "",
        "Note: `waylode_codeintel_suspects` (`GitPulse/src-tauri/src/codeintel/suspects.rs`) invokes `dc_regress::suspects` through `dc_regress_store::StoreGraph` — the exact same analysis engine and store adapter as `devmap suspects` — and maps `SymptomNotFound` / `GitUnavailable` / `GraphEmpty` to `available: false` (fatal refusal) while surfacing non-fatal `unavailable` entries via `walk_incomplete`.",
        "",
        "| Arm | Cases | Hit@1 | Hit@5 | MRR | Refusal Rate | `complete: false` Rate | Median Wall (s) | Wall Spread (min / IQR / max) |",
        "|---|---:|---:|---:|---:|---:|---:|---:|---:|",
    ])
    for label, key in [
        ("`devmap suspects` / `waylode_codeintel_suspects`", "devmap_suspects"),
        ("`devmap suspects` (`DEVMAP_EXP_SUSPECTS_FUSION=1`)", "devmap_suspects_exp"),
        ("`git blame` recency (symptom file)", "git_blame_recency"),
    ]:
        m = susp["overall"].get(key)
        if not m or m.get("cases", 0) == 0:
            continue
        med_wall = f"{m['median_wall_s']:.3f}" if m.get("median_wall_s") is not None else "—"
        if m.get("min_wall_s") is not None and m.get("iqr_wall_s") is not None and m.get("max_wall_s") is not None:
            spread_wall = f"{m['min_wall_s']:.3f} / {m['iqr_wall_s']:.3f} / {m['max_wall_s']:.3f}"
        else:
            spread_wall = "—"
        lines.append(
            f"| {label} | {m['cases']} | {m['hit_at_1']:.1%} ({m['hit_at_1_count']}/{m['cases']}) | "
            f"{m['hit_at_5']:.1%} ({m['hit_at_5_count']}/{m['cases']}) | {m['mrr']:.3f} | "
            f"{m['refusal_rate']:.1%} ({m['refusal_count']}) | {m['incomplete_rate']:.1%} ({m['incomplete_count']}) | "
            f"{med_wall} | {spread_wall} |"
        )

    lines.extend([
        "",
        "### Per-Repository Suspects Breakdown",
        "",
        "| Repo (Language) | Cases | `devmap suspects` Hit@1 / Hit@5 / MRR (Refusal) | `git blame` Hit@1 / Hit@5 / MRR |",
        "|---|---:|---|---|",
    ])
    for repo_meta in prov["repositories"]:
        rname = repo_meta["name"]
        rm = susp["by_repo"].get(rname, {})
        if not rm or rm.get("devmap_suspects", {}).get("cases", 0) == 0:
            continue
        ds = rm["devmap_suspects"]
        gb = rm["git_blame_recency"]
        lines.append(
            f"| `{repo_meta['repo']}` ({repo_meta['language']}) | {ds['cases']} | "
            f"{ds['hit_at_1']:.1%} / {ds['hit_at_5']:.1%} / {ds['mrr']:.3f} ({ds['refusal_rate']:.1%}) | "
            f"{gb['hit_at_1']:.1%} / {gb['hit_at_5']:.1%} / {gb['mrr']:.3f} |"
        )

    lines.extend([
        "",
        "## 4. Provenance & Reproducibility",
        "",
        f"- **Run timestamp (UTC):** `{prov['timestamp_utc']}`",
        f"- **Repeats:** `{prov['repeats']}` (deterministic evaluation on clean frozen worktrees; offline env enforced)",
        f"- **Host 1m load range:** `[{prov['load_1m_range'][0]:.2f}, {prov['load_1m_range'][1]:.2f}]`",
        f"- **Owner repositories excluded:** `{', '.join(prov['excluded_owner_repos'])}`",
    ])

    impact_spread = blast["overall"].get("devmap_impact", {}).get("spread")
    blast_spread = blast["overall"].get("devmap_blast", {}).get("spread")
    susp_spread = susp["overall"].get("devmap_suspects", {}).get("spread")
    blame_spread = susp["overall"].get("git_blame_recency", {}).get("spread")
    if impact_spread or blast_spread or susp_spread or blame_spread:
        lines.extend([
            "",
            "### Repeat Spread (min / median / max / p90)",
            "",
            "| Suite / Metric | Min | Median | Max | p90 |",
            "|---|---:|---:|---:|---:|",
        ])

        def _fmt_spread(sp: dict | None, pct: bool = False) -> str:
            if not sp or sp.get("min") is None:
                return "— | — | — | —"
            if pct:
                return f"{sp['min']:.1%} | {sp['median']:.1%} | {sp['max']:.1%} | {sp['p90']:.1%}"
            return f"{sp['min']:.4f} | {sp['median']:.4f} | {sp['max']:.4f} | {sp['p90']:.4f}"

        def _fmt_spread_compact(sp: dict | None, pct: bool = True) -> str:
            if not sp or sp.get("min") is None:
                return "—"
            if pct:
                return f"{sp['min']:.1%} / {sp['median']:.1%} / {sp['max']:.1%} / {sp['p90']:.1%}"
            return f"{sp['min']:.4f} / {sp['median']:.4f} / {sp['max']:.4f} / {sp['p90']:.4f}"

        if impact_spread:
            if impact_spread.get("micro_precision"):
                lines.append(f"| `devmap impact` Micro Precision | {_fmt_spread(impact_spread.get('micro_precision'), pct=True)} |")
            if impact_spread.get("micro_recall"):
                lines.append(f"| `devmap impact` Micro Recall | {_fmt_spread(impact_spread.get('micro_recall'), pct=True)} |")
            if impact_spread.get("macro_precision"):
                lines.append(f"| `devmap impact` Macro Precision | {_fmt_spread(impact_spread.get('macro_precision'), pct=True)} |")
            if impact_spread.get("macro_recall"):
                lines.append(f"| `devmap impact` Macro Recall | {_fmt_spread(impact_spread.get('macro_recall'), pct=True)} |")
            lines.append(f"| `devmap impact` Wall (s) | {_fmt_spread(impact_spread.get('wall_s'))} |")
        if blast_spread:
            if blast_spread.get("micro_precision"):
                lines.append(f"| `devmap blast` Micro Precision | {_fmt_spread(blast_spread.get('micro_precision'), pct=True)} |")
            if blast_spread.get("micro_recall"):
                lines.append(f"| `devmap blast` Micro Recall | {_fmt_spread(blast_spread.get('micro_recall'), pct=True)} |")
            if blast_spread.get("macro_precision"):
                lines.append(f"| `devmap blast` Macro Precision | {_fmt_spread(blast_spread.get('macro_precision'), pct=True)} |")
            if blast_spread.get("macro_recall"):
                lines.append(f"| `devmap blast` Macro Recall | {_fmt_spread(blast_spread.get('macro_recall'), pct=True)} |")
            lines.append(f"| `devmap blast` Wall (s) | {_fmt_spread(blast_spread.get('wall_s'))} |")
        if susp_spread:
            if susp_spread.get("hit_at_5"):
                lines.append(f"| `devmap suspects` Hit@5 | {_fmt_spread(susp_spread.get('hit_at_5'), pct=True)} |")
            lines.append(f"| `devmap suspects` Wall (s) | {_fmt_spread(susp_spread.get('wall_s'))} |")
        if blame_spread:
            if blame_spread.get("hit_at_5"):
                lines.append(f"| `git blame` Hit@5 | {_fmt_spread(blame_spread.get('hit_at_5'), pct=True)} |")
            lines.append(f"| `git blame` Wall (s) | {_fmt_spread(blame_spread.get('wall_s'))} |")

        per_repo_spread_rows: list[str] = []
        for repo_meta in prov["repositories"]:
            rname = repo_meta["name"]
            b_sp = blast["by_repo"].get(rname, {}).get("devmap_impact", {}).get("spread")
            s_sp = susp["by_repo"].get(rname, {}).get("devmap_suspects", {}).get("spread")
            if not b_sp and not s_sp:
                continue
            per_repo_spread_rows.append(
                f"| `{repo_meta['repo']}` ({repo_meta['language']}) | "
                f"{_fmt_spread_compact(b_sp.get('micro_precision') if b_sp else None)} | "
                f"{_fmt_spread_compact(b_sp.get('micro_recall') if b_sp else None)} | "
                f"{_fmt_spread_compact(b_sp.get('macro_precision') if b_sp else None)} | "
                f"{_fmt_spread_compact(b_sp.get('macro_recall') if b_sp else None)} | "
                f"{_fmt_spread_compact(s_sp.get('hit_at_5') if s_sp else None)} |"
            )
        if per_repo_spread_rows:
            lines.extend([
                "",
                "### Per-Repository Repeat Spread (min / median / max / p90)",
                "",
                "| Repo (Language) | `devmap impact` Micro Precision | `devmap impact` Micro Recall | `devmap impact` Macro Precision | `devmap impact` Macro Recall | `devmap suspects` Hit@5 |",
                "|---|---|---|---|---|---|",
                *per_repo_spread_rows,
            ])

    lines.extend([
        "",
        "### Pinned External Corpus",
        "",
        "| Repository | Language | Pinned Commit | LSP Server |",
        "|---|---|---|---|",
    ])
    for r in prov["repositories"]:
        lines.append(f"| `{r['repo']}` | {r['language']} | `{r['pinned_commit']}` | `{r['lsp_server']}` |")

    lines.extend([
        "",
        "### Binary Digests (SHA-256)",
        "",
        "| Tool | Path | SHA-256 |",
        "|---|---|---|",
    ])
    for tool, info in sorted(prov["binaries"].items()):
        lines.append(f"| `{tool}` | `{info['path']}` | `{info['sha256']}` |")

    lsp_skipped = any(
        lsp_not_run(m) for m in (*blast["overall"].values(), *susp["overall"].values())
    )
    lines.extend([
        "",
        "### Reproducing",
        "",
        "```bash",
        "python3 benchmarks/accuracy/run_accuracy.py \\",
        "  --corpus benchmarks/accuracy/corpus.json \\",
        "  --repos-dir /tmp/accuracy-corpus \\",
        "  --devmap rust/target/release/devmap \\",
        f"  --cases-dir benchmarks/results/accuracy/{summary['run_id']} \\",
        f"  --repeats {prov['repeats']} \\",
        *(["  --include-experimental-arms \\"] if prov.get("experimental_arms") else []),
        *(["  --skip-lsp \\"] if lsp_skipped else []),
        "  --out /tmp/accuracy-repro",
        "```",
        "",
    ])
    return "\n".join(lines)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--corpus", type=Path, default=None)
    parser.add_argument("--repos-dir", type=Path, default=None)
    parser.add_argument("--devmap", type=Path, default=None)
    parser.add_argument("--cases-dir", type=Path, default=None)
    parser.add_argument("--out", type=Path, default=None)
    parser.add_argument("--run-id", default=None)
    parser.add_argument("--lsp-timeout", type=float, default=12.0)
    parser.add_argument("--limit-blast", type=int, default=0)
    parser.add_argument("--limit-suspects", type=int, default=0)
    parser.add_argument("--jobs", type=int, default=0,
                        help="repositories to run at once (default: all); lower it when the host has few cores")
    parser.add_argument(
        "--repeats",
        type=int,
        default=3,
        help="Number of timed repetitions per case arm (default: 3)",
    )
    parser.add_argument(
        "--peer-adapters",
        action="append",
        default=[],
        help="Optional competitor peer adapter(s) to evaluate offline (name or name=/path/to/bin; comma-separated or repeatable)",
    )
    parser.add_argument(
        "--peer-timeout",
        type=float,
        default=120.0,
        help="Timeout in seconds for each peer adapter build/query invocation (default: 120.0)",
    )
    parser.add_argument(
        "--check-adapters",
        action="store_true",
        default=False,
        help="Probe specified --peer-adapters binaries (--version, --help flags, MCP tools/list) and fail fast on drift",
    )
    parser.add_argument(
        "--preflight-timeout",
        type=float,
        default=15.0,
        help="Timeout in seconds per adapter preflight probe (default: 15.0)",
    )
    parser.add_argument(
        "--include-experimental-arms",
        action="store_true",
        default=False,
        help="Also run the flag-gated experimental arm (DEVMAP_EXP_SUSPECTS_FUSION=1)",
    )
    parser.add_argument(
        "--skip-lsp",
        action="store_true",
        default=False,
        help="Skip LSP baseline queries when external language servers are not installed on the host",
    )
    args = parser.parse_args(argv)
    if args.repeats < 1:
        raise SystemExit("--repeats must be >= 1")

    peer_adapters = parse_peer_adapters(args.peer_adapters)

    if args.check_adapters:
        if not peer_adapters:
            raise SystemExit("--check-adapters requires at least one --peer-adapters specification")
        report = run_preflight_suite(
            [(adapter.plugin, bin_path) for adapter, bin_path in peer_adapters],
            timeout=args.preflight_timeout,
        )
        print(json.dumps(report, indent=2))
        if not report["ok"]:
            return 1
        if args.corpus is None:
            return 0

    for flag, val in (
        ("--corpus", args.corpus),
        ("--repos-dir", args.repos_dir),
        ("--devmap", args.devmap),
        ("--cases-dir", args.cases_dir),
    ):
        if val is None:
            raise SystemExit(f"missing required argument: {flag}")

    corpus = json.loads(args.corpus.read_text())
    for repo_meta in corpus["repositories"]:
        if any(ex in repo_meta["repo"].lower() or ex == repo_meta["name"].lower() for ex in EXCLUDED_OWNER_REPOS):
            raise SystemExit(f"owner repository forbidden: {repo_meta['repo']}")

    devmap_bin = args.devmap.resolve()
    if not devmap_bin.is_file():
        raise SystemExit(f"devmap binary not found: {devmap_bin}")
    rg_bin = shutil.which("rg")
    if not rg_bin:
        raise SystemExit("rg binary not found on PATH")

    lsp_bins: dict[str, str] = {}
    if not args.skip_lsp:
        for r in corpus["repositories"]:
            srv = r["lsp_server"]
            b = resolve_lsp_binary(srv)
            if not b:
                raise SystemExit(f"LSP binary not found: {srv}")
            lsp_bins[srv] = b

    binaries_prov: dict[str, dict[str, str]] = {
        "devmap": {
            "path": str(devmap_bin),
            "sha256": sha256_file(devmap_bin),
            "version": probe_binary_version(devmap_bin),
        },
        "rg": {"path": rg_bin, "sha256": sha256_file(Path(rg_bin))},
    }
    for srv, bpath in lsp_bins.items():
        binaries_prov[srv] = {"path": bpath, "sha256": sha256_file(Path(bpath))}

    manifest_tools: dict[str, dict[str, str]] = {
        "devmap": {"label": "DevMap", "version": binaries_prov["devmap"]["version"]},
    }
    for adapter, bin_path in peer_adapters:
        version_str = probe_binary_version(bin_path, adapter.version_args)
        binaries_prov[adapter.name] = {
            "path": str(bin_path),
            "sha256": sha256_file(bin_path),
            "version": version_str,
        }
        manifest_tools[adapter.name] = {"label": adapter.label, "version": version_str}

    blast_cases = json.loads((args.cases_dir / "blast_cases.json").read_text())
    suspects_cases = json.loads((args.cases_dir / "suspects_cases.json").read_text())
    if args.limit_blast > 0:
        blast_cases = blast_cases[: args.limit_blast]
    if args.limit_suspects > 0:
        suspects_cases = suspects_cases[: args.limit_suspects]

    repo_by_name = {r["name"]: r for r in corpus["repositories"]}
    out_dir = resolve_output_dir(args.out)
    out_dir.mkdir(parents=True, exist_ok=True)
    run_id = args.run_id or out_dir.name

    loads: list[float] = [os.getloadavg()[0]]
    blast_rows: list[dict] = []
    suspects_rows: list[dict] = []

    scratch_root = Path(tempfile.mkdtemp(prefix="devmap-accuracy-"))
    try:
        # Create one clean detached worktree per repo under scratch_root
        worktrees: dict[str, Path] = {}
        for rname, rmeta in repo_by_name.items():
            repo_dir = (args.repos_dir / rname).resolve()
            wt = scratch_root / f"wt-{rname}"
            run_cmd(["git", "-C", str(repo_dir), "worktree", "add", "--detach", str(wt), rmeta["pinned_commit"]])
            worktrees[rname] = wt

        def eval_repo(rname: str) -> tuple[list[dict], list[dict], list[float]]:
            rmeta = repo_by_name[rname]
            wt = worktrees[rname]
            r_blast = [c for c in blast_cases if c["repo"] == rname]
            r_susp = [c for c in suspects_cases if c["repo"] == rname]
            local_blast: list[dict] = []
            local_susp: list[dict] = []
            local_loads: list[float] = []
            db_parent = scratch_root / f"db-{rname}-parent.sqlite"
            db_commit = scratch_root / f"db-{rname}-commit.sqlite"
            db_until = scratch_root / f"db-{rname}-until.sqlite"

            for idx, case in enumerate(r_blast, start=1):
                gt = set(case["ground_truth_caller_files"])
                local_loads.append(os.getloadavg()[0])

                ensure_clean_checkout(wt, case["parent_commit"])
                db_parent.unlink(missing_ok=True)
                build_p = run_cmd([str(devmap_bin), "--db", str(db_parent), "--progress", "never", "build", "--full", str(wt)])
                if build_p.returncode != 0:
                    raise RuntimeError(f"devmap build failed on {case['case_id']} parent: {build_p.stderr[-500:]}")

                dm_imp = run_repeated(
                    lambda: run_devmap_impact(
                        devmap_bin, db_parent, wt, case["symbol"], case["def_file"], qualified_first=True
                    ),
                    args.repeats,
                )
                # The default answer stops at 2,000 tokens. Peers are asked for everything.
                dm_imp_all = run_repeated(
                    lambda: run_devmap_impact(
                        devmap_bin, db_parent, wt, case["symbol"], case["def_file"], budget=IMPACT_BUDGET_ALL
                    ),
                    args.repeats,
                )
                dm_imp_legacy = run_repeated(
                    lambda: run_devmap_impact(
                        devmap_bin, db_parent, wt, case["symbol"], case["def_file"], qualified_first=False
                    ),
                    args.repeats,
                )
                dm_blast_at = run_repeated(
                    lambda: run_devmap_blast_at(
                        devmap_bin, db_parent, wt, case["def_file"], int(case["def_line"])
                    ),
                    args.repeats,
                )
                rg_res = run_repeated(
                    lambda: run_rg_baseline(wt, case["symbol"], case["def_file"], rmeta["extensions"], rg_bin),
                    args.repeats,
                )
                if args.skip_lsp:
                    lsp_res = {
                        "ok": False,
                        "error": LSP_SKIPPED,
                        "files": [],
                        **compute_wall_stats([]),
                    }
                else:
                    lsp_res = run_repeated(
                        lambda: query_lsp_references(
                            wt,
                            case["def_file"],
                            case["def_line"],
                            case["def_col"],
                            rmeta["language"],
                            rmeta["lsp_server"],
                            lsp_bins[rmeta["lsp_server"]],
                            timeout_s=args.lsp_timeout,
                        ),
                        args.repeats,
                    )
                lsp_files = {f for f in lsp_res["files"] if f != case["def_file"]}

                peer_results: dict[str, dict] = {}
                for adapter, bin_path in peer_adapters:
                    # Short: CBM's socket lives in here, and a socket path has a length limit.
                    peer_state = scratch_root / f"p{zlib.crc32(f'{adapter.name}-{rname}-{idx}'.encode()):08x}"
                    if peer_state.exists():
                        shutil.rmtree(peer_state, ignore_errors=True)
                    peer_state.mkdir(parents=True, exist_ok=True)
                    peer_proj = f"{rname}-{adapter.name}-{idx}"
                    build_argv = adapter.build_cmd(
                        bin_path, wt, peer_state, peer_proj, language=rmeta["language"]
                    )
                    build_ok = True
                    build_err: str | None = None
                    run_peer_lifecycle(adapter, bin_path, wt, peer_state, peer_proj, "start")
                    if build_argv is not None:
                        try:
                            bp = run_cmd(
                                build_argv,
                                cwd=wt,
                                timeout=args.peer_timeout,
                                extra_env=adapter.env_overrides(peer_state),
                            )
                            if bp.returncode != 0:
                                build_ok = False
                                build_err = (bp.stderr or bp.stdout or f"build exit {bp.returncode}").strip()[-300:]
                        except subprocess.TimeoutExpired:
                            build_ok = False
                            build_err = f"build timeout after {args.peer_timeout}s"

                    if build_ok:
                        p_res = run_repeated(
                            lambda a=adapter, b=bin_path, st=peer_state, pr=peer_proj: run_peer_blast_adapter(
                                a, b, wt, st, pr, case["symbol"], case["def_file"],
                                language=rmeta["language"], timeout=args.peer_timeout
                            ),
                            args.repeats,
                        )
                    else:
                        p_res = {
                            "ok": False,
                            "error": build_err,
                            "files": [],
                            **compute_wall_stats([]),
                        }
                    run_peer_lifecycle(adapter, bin_path, wt, peer_state, peer_proj, "stop")
                    p_repeat_metrics = [
                        {
                            **compute_prf(set(rep.get("files", [])), gt),
                            "wall_s": rep.get("wall_s"),
                        }
                        for rep in (p_res.get("repeat_results") or [p_res])
                    ]
                    p_res_clean = {k: v for k, v in p_res.items() if k != "repeat_results"}
                    peer_results[adapter.arm] = {
                        **compute_prf(set(p_res["files"]), gt),
                        **p_res_clean,
                        "repeat_metrics": p_repeat_metrics,
                    }

                ensure_clean_checkout(wt, case["commit"])
                db_commit.unlink(missing_ok=True)
                build_c = run_cmd([str(devmap_bin), "--db", str(db_commit), "--progress", "never", "build", "--full", str(wt)])
                if build_c.returncode != 0:
                    raise RuntimeError(f"devmap build failed on {case['case_id']} commit: {build_c.stderr[-500:]}")
                dm_blast = run_repeated(
                    lambda: run_devmap_blast(devmap_bin, db_commit, wt, case["parent_commit"], case["def_file"]),
                    args.repeats,
                )
                seeded_gt_overlap = sorted(set(dm_blast["seeded_caller_files"]) & gt)

                def _blast_arm_row(res_dict: dict, files_key: str = "files", exclude_file: str | None = None) -> dict:
                    reps = res_dict.get("repeat_results") or [res_dict]
                    repeat_metrics = [
                        {
                            **compute_prf(
                                {f for f in rep.get(files_key, []) if f != exclude_file}
                                if exclude_file is not None
                                else set(rep.get(files_key, [])),
                                gt,
                            ),
                            "wall_s": rep.get("wall_s"),
                        }
                        for rep in reps
                    ]
                    clean = {k: v for k, v in res_dict.items() if k != "repeat_results"}
                    pred = (
                        {f for f in res_dict.get(files_key, []) if f != exclude_file}
                        if exclude_file is not None
                        else set(res_dict.get(files_key, []))
                    )
                    return {**compute_prf(pred, gt), **clean, "repeat_metrics": repeat_metrics}

                dm_imp_namesake_reps = [
                    {
                        **compute_prf(set(rep.get("files_with_namesakes", [])), gt),
                        "wall_s": rep.get("wall_s"),
                    }
                    for rep in (dm_imp.get("repeat_results") or [dm_imp])
                ]
                lsp_repeat_metrics = [
                    {
                        **compute_prf({f for f in rep.get("files", []) if f != case["def_file"]}, gt),
                        "wall_s": rep.get("wall_s"),
                    }
                    for rep in (lsp_res.get("repeat_results") or [lsp_res])
                ]

                local_blast.append({
                    "suite": "blast_radius",
                    "case_id": case["case_id"],
                    "repo": rname,
                    "language": rmeta["language"],
                    "commit": case["commit"],
                    "parent_commit": case["parent_commit"],
                    "symbol": case["symbol"],
                    "def_file": case["def_file"],
                    "ground_truth_count": len(gt),
                    "devmap_impact": _blast_arm_row(dm_imp),
                    "devmap_impact_all": _blast_arm_row(dm_imp_all),
                    "devmap_impact_legacy": _blast_arm_row(dm_imp_legacy),
                    "devmap_impact_with_namesakes": {
                        **compute_prf(set(dm_imp["files_with_namesakes"]), gt),
                        "files": dm_imp["files_with_namesakes"],
                        "wall_s": dm_imp["wall_s"],
                        "wall_samples_s": dm_imp["wall_samples_s"],
                        "wall_min_s": dm_imp["wall_min_s"],
                        "wall_median_s": dm_imp["wall_median_s"],
                        "wall_max_s": dm_imp["wall_max_s"],
                        "wall_iqr_s": dm_imp["wall_iqr_s"],
                        "repeat_metrics": dm_imp_namesake_reps,
                    },
                    "devmap_blast": {
                        **_blast_arm_row(dm_blast),
                        "seeded_gt_overlap": seeded_gt_overlap,
                    },
                    "devmap_blast_at": _blast_arm_row(dm_blast_at),
                    "rg": _blast_arm_row(rg_res),
                    "lsp": {
                        **compute_prf(lsp_files, gt),
                        "ok": lsp_res["ok"],
                        "error": lsp_res["error"],
                        "files": sorted(lsp_files),
                        "wall_s": lsp_res["wall_s"],
                        "wall_samples_s": lsp_res["wall_samples_s"],
                        "wall_min_s": lsp_res["wall_min_s"],
                        "wall_median_s": lsp_res["wall_median_s"],
                        "wall_max_s": lsp_res["wall_max_s"],
                        "wall_iqr_s": lsp_res["wall_iqr_s"],
                        "repeat_metrics": lsp_repeat_metrics,
                    },
                    **peer_results,
                })
                if idx % 10 == 0 or idx == len(r_blast):
                    print(f"[{rname} blast] {idx}/{len(r_blast)} completed", file=sys.stderr, flush=True)

            for idx, case in enumerate(r_susp, start=1):
                local_loads.append(os.getloadavg()[0])
                ensure_clean_checkout(wt, case["until_commit"])
                db_until.unlink(missing_ok=True)
                build_u = run_cmd([str(devmap_bin), "--db", str(db_until), "--progress", "never", "build", "--full", str(wt)])
                if build_u.returncode != 0:
                    raise RuntimeError(f"devmap build failed on {case['case_id']}: {build_u.stderr[-500:]}")

                dm_susp = run_repeated(
                    lambda: run_devmap_suspects(
                        devmap_bin, db_until, wt, case["symptom_symbol"], case["symptom_file"], case["since_commit"]
                    ),
                    args.repeats,
                )
                dm_susp_exp: dict | None = None
                if args.include_experimental_arms:
                    dm_susp_exp = run_repeated(
                        lambda: run_devmap_suspects(
                            devmap_bin,
                            db_until,
                            wt,
                            case["symptom_symbol"],
                            case["symptom_file"],
                            case["since_commit"],
                            extra_env={"DEVMAP_EXP_SUSPECTS_FUSION": "1"},
                        ),
                        args.repeats,
                    )
                blame_res = run_repeated(
                    lambda: run_git_blame_recency(wt, case["symptom_file"], case["since_commit"], case["until_commit"]),
                    args.repeats,
                )
                dm_rank = compute_rank_metrics(dm_susp["ranked_commits"], case["culprit_commit"])
                bl_rank = compute_rank_metrics(blame_res["ranked_commits"], case["culprit_commit"])
                dm_susp_repeat_metrics = [
                    {
                        **compute_rank_metrics(rep.get("ranked_commits", []), case["culprit_commit"]),
                        "wall_s": rep.get("wall_s"),
                    }
                    for rep in (dm_susp.get("repeat_results") or [dm_susp])
                ]
                dm_susp_exp_row: dict | None = None
                if dm_susp_exp is not None:
                    dm_exp_rank = compute_rank_metrics(dm_susp_exp["ranked_commits"], case["culprit_commit"])
                    dm_exp_reps = [
                        {
                            **compute_rank_metrics(rep.get("ranked_commits", []), case["culprit_commit"]),
                            "wall_s": rep.get("wall_s"),
                        }
                        for rep in (dm_susp_exp.get("repeat_results") or [dm_susp_exp])
                    ]
                    dm_susp_exp_row = {
                        **dm_exp_rank,
                        "query": dm_susp_exp["query"],
                        "complete": dm_susp_exp["complete"],
                        "refused": dm_susp_exp["refused"],
                        "waylode_available": dm_susp_exp["waylode_available"],
                        "waylode_walk_incomplete": dm_susp_exp["waylode_walk_incomplete"],
                        "unavailable": dm_susp_exp["unavailable"],
                        "cone_size": dm_susp_exp["cone_size"],
                        "blamed_symbols": dm_susp_exp["blamed_symbols"],
                        "wall_s": dm_susp_exp["wall_s"],
                        "wall_samples_s": dm_susp_exp["wall_samples_s"],
                        "wall_min_s": dm_susp_exp["wall_min_s"],
                        "wall_median_s": dm_susp_exp["wall_median_s"],
                        "wall_max_s": dm_susp_exp["wall_max_s"],
                        "wall_iqr_s": dm_susp_exp["wall_iqr_s"],
                        "repeat_metrics": dm_exp_reps,
                    }
                blame_repeat_metrics = [
                    {
                        **compute_rank_metrics(rep.get("ranked_commits", []), case["culprit_commit"]),
                        "wall_s": rep.get("wall_s"),
                    }
                    for rep in (blame_res.get("repeat_results") or [blame_res])
                ]

                local_susp.append({
                    "suite": "regression_suspects",
                    "case_id": case["case_id"],
                    "repo": rname,
                    "language": rmeta["language"],
                    "until_commit": case["until_commit"],
                    "since_commit": case["since_commit"],
                    "culprit_commit": case["culprit_commit"],
                    "symptom_symbol": case["symptom_symbol"],
                    "symptom_file": case["symptom_file"],
                    "devmap_suspects": {
                        **dm_rank,
                        "query": dm_susp["query"],
                        "complete": dm_susp["complete"],
                        "refused": dm_susp["refused"],
                        "waylode_available": dm_susp["waylode_available"],
                        "waylode_walk_incomplete": dm_susp["waylode_walk_incomplete"],
                        "unavailable": dm_susp["unavailable"],
                        "cone_size": dm_susp["cone_size"],
                        "blamed_symbols": dm_susp["blamed_symbols"],
                        "wall_s": dm_susp["wall_s"],
                        "wall_samples_s": dm_susp["wall_samples_s"],
                        "wall_min_s": dm_susp["wall_min_s"],
                        "wall_median_s": dm_susp["wall_median_s"],
                        "wall_max_s": dm_susp["wall_max_s"],
                        "wall_iqr_s": dm_susp["wall_iqr_s"],
                        "repeat_metrics": dm_susp_repeat_metrics,
                    },
                    **(
                        {"devmap_suspects_exp": dm_susp_exp_row}
                        if dm_susp_exp_row is not None
                        else {}
                    ),
                    "git_blame_recency": {
                        **bl_rank,
                        "complete": blame_res["complete"],
                        "refused": blame_res["refused"],
                        "wall_s": blame_res["wall_s"],
                        "wall_samples_s": blame_res["wall_samples_s"],
                        "wall_min_s": blame_res["wall_min_s"],
                        "wall_median_s": blame_res["wall_median_s"],
                        "wall_max_s": blame_res["wall_max_s"],
                        "wall_iqr_s": blame_res["wall_iqr_s"],
                        "repeat_metrics": blame_repeat_metrics,
                    },
                })
                if idx % 10 == 0 or idx == len(r_susp):
                    print(f"[{rname} suspects] {idx}/{len(r_susp)} completed", file=sys.stderr, flush=True)

            return local_blast, local_susp, local_loads

        with ThreadPoolExecutor(max_workers=max(1, args.jobs or len(repo_by_name))) as pool:
            futures = [pool.submit(eval_repo, rname) for rname in sorted(repo_by_name)]
            for fut in futures:
                lb, ls, ll = fut.result()
                blast_rows.extend(lb)
                suspects_rows.extend(ls)
                loads.extend(ll)
        blast_rows.sort(key=lambda r: r["case_id"])
        suspects_rows.sort(key=lambda r: r["case_id"])

        # Clean up worktrees cleanly
        for rname, wt in worktrees.items():
            repo_dir = (args.repos_dir / rname).resolve()
            run_cmd(["git", "-C", str(repo_dir), "worktree", "remove", "--force", str(wt)])
    finally:
        shutil.rmtree(scratch_root, ignore_errors=True)

    # Verify binary hashes did not change during run
    if sha256_file(devmap_bin) != binaries_prov["devmap"]["sha256"]:
        raise SystemExit("devmap binary changed during benchmark; results invalid")
    for adapter, bin_path in peer_adapters:
        if sha256_file(bin_path) != binaries_prov[adapter.name]["sha256"]:
            raise SystemExit(f"{adapter.name} binary changed during benchmark; results invalid")

    blast_arms = (
        "devmap_impact",
        "devmap_impact_all",
        "devmap_impact_legacy",
        "devmap_impact_with_namesakes",
        "devmap_blast",
        "devmap_blast_at",
        "rg",
        "lsp",
        *(adapter.arm for adapter, _ in peer_adapters),
    )
    blast_overall = {
        arm: aggregate_blast_arm(blast_rows, arm)
        for arm in blast_arms
    }
    blast_by_repo = {
        rname: {
            arm: aggregate_blast_arm(
                [r for r in blast_rows if r["repo"] == rname],
                arm,
            )
            for arm in blast_arms
        }
        for rname in repo_by_name
    }
    suspects_arms = (
        "devmap_suspects",
        *(("devmap_suspects_exp",) if args.include_experimental_arms else ()),
        "git_blame_recency",
    )
    suspects_overall = {
        arm: aggregate_suspects_arm(suspects_rows, arm)
        for arm in suspects_arms
    }
    suspects_by_repo = {
        rname: {
            arm: aggregate_suspects_arm(
                [r for r in suspects_rows if r["repo"] == rname],
                arm,
            )
            for arm in suspects_arms
        }
        for rname in repo_by_name
    }

    verdicts = evaluate_verdicts(blast_overall, suspects_overall)
    exp_verdicts = evaluate_experimental_verdicts(suspects_overall, suspects_rows)

    now_utc = datetime.now(timezone.utc)
    summary = {
        "schema_version": 1,
        "run_id": run_id,
        "run_date": now_utc.strftime("%Y-%m-%d"),
        "tools": manifest_tools,
        "provenance": {
            "timestamp_utc": now_utc.strftime("%Y-%m-%dT%H:%M:%SZ"),
            "repeats": args.repeats,
            "offline_measurement": True,
            "experimental_arms": bool(args.include_experimental_arms),
            "peer_adapters": [adapter.name for adapter, _ in peer_adapters],
            "excluded_owner_repos": sorted(EXCLUDED_OWNER_REPOS),
            "binaries": binaries_prov,
            "repositories": corpus["repositories"],
            "corpus_scale": {
                "blast_cases": len(blast_rows),
                "suspects_cases": len(suspects_rows),
                "total_measurements": (len(blast_rows) + len(suspects_rows)) * args.repeats,
                "by_repo": {
                    rname: {
                        "blast_cases": sum(1 for r in blast_rows if r["repo"] == rname),
                        "suspects_cases": sum(1 for r in suspects_rows if r["repo"] == rname),
                    }
                    for rname in repo_by_name
                },
            },
            "load_1m_range": [round(min(loads), 3), round(max(loads), 3)],
        },
        "blast_radius": {
            "cases": len(blast_rows),
            "overall": blast_overall,
            "by_repo": blast_by_repo,
        },
        "regression_suspects": {
            "cases": len(suspects_rows),
            "overall": suspects_overall,
            "by_repo": suspects_by_repo,
        },
        "verdicts": verdicts,
        **({"experimental_verdicts": exp_verdicts} if exp_verdicts else {}),
    }

    # Write outputs
    (out_dir / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")
    with (out_dir / "measurements.jsonl").open("w", encoding="utf-8") as fh:
        for row in blast_rows + suspects_rows:
            fh.write(json.dumps(row, sort_keys=True) + "\n")
    (out_dir / "REPORT.md").write_text(render_report(summary))
    # Pin corpus & case manifests inside run folder
    shutil.copy2(args.corpus, out_dir / "corpus.json")
    if (args.cases_dir / "blast_cases.json").resolve() != (out_dir / "blast_cases.json").resolve():
        shutil.copy2(args.cases_dir / "blast_cases.json", out_dir / "blast_cases.json")
    if (args.cases_dir / "suspects_cases.json").resolve() != (out_dir / "suspects_cases.json").resolve():
        shutil.copy2(args.cases_dir / "suspects_cases.json", out_dir / "suspects_cases.json")

    print(json.dumps(verdicts, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
