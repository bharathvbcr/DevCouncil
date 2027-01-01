#!/usr/bin/env python3
"""Standalone offline comparator for PR review benchmark summary.json artifacts.

Validates run provenance compatibility (schema_version, corpus_version,
execution_mode, provider, endpoint_class, resolved_endpoint, models_used, and
signed Manvi attestation status) before computing paired per-repeat deltas with
bootstrap 95% CIs. Fails closed on incompatibilities and rejects unsigned
legacy baselines unless an explicit override flag is passed.

Usage:
    python3 benchmarks/compare_pr_review_runs.py \
        --baseline /path/to/old/summary.json \
        --candidate /path/to/new/summary.json
"""
from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path
from typing import Any


MANVI_ARMS: frozenset[str] = frozenset(
    {
        "manvi_work_review_pr",
        "manvi_full",
        "manvi_no_devmap",
        "manvi_no_devcouncil",
        "manvi_bare_llm",
        "lappi_pr_plus_manvi_full",
    }
)


class ProvenanceCompatibilityError(ValueError):
    """Raised when two benchmark summaries are incompatible for paired comparison."""

    def __init__(self, reasons: list[str], report: dict[str, Any]) -> None:
        self.reasons = list(reasons)
        self.report = report
        super().__init__("Incompatible benchmark runs: " + "; ".join(self.reasons))


def _load_delta_estimator():
    """Import `_compute_arm_pair_deltas` lazily to support both script and package imports."""
    try:
        from benchmarks.pr_review_bench import _compute_arm_pair_deltas  # type: ignore[import-not-found]
        return _compute_arm_pair_deltas
    except ImportError:
        from pr_review_bench import _compute_arm_pair_deltas  # type: ignore[import-not-found]
        return _compute_arm_pair_deltas


def _norm_str(val: Any) -> str:
    return str(val).strip() if val is not None else ""


def _norm_models(val: Any) -> list[str]:
    if not isinstance(val, list):
        return []
    return sorted({str(m).strip() for m in val if str(m).strip()})


def _extract_manvi_provenance(summary: dict[str, Any]) -> dict[str, Any] | None:
    prov = summary.get("provenance")
    if not isinstance(prov, dict):
        return None
    manvi = prov.get("manvi")
    if isinstance(manvi, dict):
        return manvi
    return None


def _extract_binary_versions(summary: dict[str, Any]) -> dict[str, dict[str, Any]]:
    prov = summary.get("provenance")
    if not isinstance(prov, dict):
        return {}
    binaries = prov.get("binaries")
    out: dict[str, dict[str, Any]] = {}
    if isinstance(binaries, dict):
        for name, info in binaries.items():
            if isinstance(info, dict):
                out[str(name)] = dict(info)
    manvi = prov.get("manvi")
    if isinstance(manvi, dict) and "manvi" not in out:
        out["manvi"] = {
            "version": manvi.get("manvi_version"),
            "commit": manvi.get("manvi_commit"),
            "source": "attestation" if manvi.get("attested") else "probe",
        }
    return out


def compute_binary_version_diffs(
    baseline_summary: dict[str, Any],
    candidate_summary: dict[str, Any],
) -> dict[str, dict[str, Any]]:
    """Compute per-binary version/commit diffs between baseline and candidate summaries."""
    base_bins = _extract_binary_versions(baseline_summary)
    cand_bins = _extract_binary_versions(candidate_summary)
    diffs: dict[str, dict[str, Any]] = {}
    for name in sorted(set(base_bins) | set(cand_bins)):
        b_info = base_bins.get(name) or {}
        c_info = cand_bins.get(name) or {}
        b_ver = _norm_str(b_info.get("version"))
        c_ver = _norm_str(c_info.get("version"))
        b_commit = _norm_str(b_info.get("commit"))
        c_commit = _norm_str(c_info.get("commit"))
        b_backend = _norm_str(b_info.get("backend"))
        c_backend = _norm_str(c_info.get("backend"))
        changed = (b_ver != c_ver) or (b_commit != c_commit) or (b_backend != c_backend)
        entry: dict[str, Any] = {
            "baseline": {
                "version": b_ver or None,
                "commit": b_commit or None,
            },
            "candidate": {
                "version": c_ver or None,
                "commit": c_commit or None,
            },
            "changed": changed,
        }
        if b_backend or c_backend:
            entry["baseline"]["backend"] = b_backend or None
            entry["candidate"]["backend"] = c_backend or None
        diffs[name] = entry
    return diffs


def check_run_compatibility(
    baseline_summary: dict[str, Any],
    candidate_summary: dict[str, Any],
    *,
    allow_legacy_baseline: bool = False,
    allow_provenance_mismatch: bool = False,
) -> dict[str, Any]:
    """Validate provenance and structural compatibility between two benchmark summaries.

    Structural incompatibilities (schema_version, corpus_version, execution_mode)
    always fail closed. Legacy baselines lacking `provenance` fail closed unless
    `allow_legacy_baseline=True` (or `allow_provenance_mismatch=True`). Provider,
    endpoint, model, and attestation mismatches fail closed unless
    `allow_provenance_mismatch=True`.
    """
    structural_reasons: list[str] = []
    provenance_reasons: list[str] = []
    legacy_reasons: list[str] = []
    warnings: list[str] = []
    overrides_applied: list[str] = []

    base_schema = baseline_summary.get("schema_version")
    cand_schema = candidate_summary.get("schema_version")
    if base_schema != cand_schema:
        structural_reasons.append(
            f"schema_version_mismatch: baseline={base_schema!r} vs candidate={cand_schema!r}"
        )

    base_corpus = baseline_summary.get("corpus_version")
    cand_corpus = candidate_summary.get("corpus_version")
    if base_corpus != cand_corpus:
        structural_reasons.append(
            f"corpus_version_mismatch: baseline={base_corpus!r} vs candidate={cand_corpus!r}"
        )

    base_mode = _norm_str(baseline_summary.get("execution_mode"))
    cand_mode = _norm_str(candidate_summary.get("execution_mode"))
    if base_mode != cand_mode:
        structural_reasons.append(
            f"execution_mode_mismatch: baseline={base_mode!r} vs candidate={cand_mode!r}"
        )

    base_prov = baseline_summary.get("provenance")
    cand_prov = candidate_summary.get("provenance")
    if not isinstance(base_prov, dict):
        legacy_reasons.append(
            "legacy_baseline_missing_provenance: baseline summary lacks provenance metadata "
            "(pass --allow-legacy-baseline to override)"
        )
    if not isinstance(cand_prov, dict):
        legacy_reasons.append(
            "legacy_candidate_missing_provenance: candidate summary lacks provenance metadata "
            "(pass --allow-legacy-baseline to override)"
        )

    base_arms = baseline_summary.get("arms") if isinstance(baseline_summary.get("arms"), dict) else {}
    cand_arms = candidate_summary.get("arms") if isinstance(candidate_summary.get("arms"), dict) else {}
    shared_manvi_arms = sorted(
        arm for arm in (set(base_arms) & set(cand_arms)) if arm in MANVI_ARMS
    )

    if isinstance(base_prov, dict) and isinstance(cand_prov, dict):
        base_manvi = _extract_manvi_provenance(baseline_summary)
        cand_manvi = _extract_manvi_provenance(candidate_summary)
        check_manvi = (
            base_mode == "live"
            and (
                bool(shared_manvi_arms)
                or (base_manvi is not None and cand_manvi is not None)
            )
        )
        if check_manvi:
            if base_manvi is None:
                provenance_reasons.append(
                    "baseline_missing_manvi_provenance: live run with Manvi arms lacks provenance.manvi"
                )
            if cand_manvi is None:
                provenance_reasons.append(
                    "candidate_missing_manvi_provenance: live run with Manvi arms lacks provenance.manvi"
                )
            if base_manvi is not None and cand_manvi is not None:
                base_provider = _norm_str(base_manvi.get("provider"))
                cand_provider = _norm_str(cand_manvi.get("provider"))
                if base_provider != cand_provider:
                    provenance_reasons.append(
                        f"provider_mismatch: baseline={base_provider!r} vs candidate={cand_provider!r}"
                    )

                base_ep_class = _norm_str(base_manvi.get("endpoint_class"))
                cand_ep_class = _norm_str(cand_manvi.get("endpoint_class"))
                if base_ep_class != cand_ep_class:
                    provenance_reasons.append(
                        f"endpoint_class_mismatch: baseline={base_ep_class!r} vs candidate={cand_ep_class!r}"
                    )

                base_endpoint = _norm_str(base_manvi.get("resolved_endpoint"))
                cand_endpoint = _norm_str(cand_manvi.get("resolved_endpoint"))
                if base_endpoint != cand_endpoint:
                    provenance_reasons.append(
                        f"endpoint_mismatch: baseline={base_endpoint!r} vs candidate={cand_endpoint!r}"
                    )

                base_models = _norm_models(base_manvi.get("models_used"))
                cand_models = _norm_models(cand_manvi.get("models_used"))
                if base_models != cand_models:
                    provenance_reasons.append(
                        f"model_mismatch: baseline={base_models!r} vs candidate={cand_models!r}"
                    )

                if shared_manvi_arms:
                    has_verified_manvi = any(
                        (base_arms.get(a) or {}).get("status") == "verified"
                        and (cand_arms.get(a) or {}).get("status") == "verified"
                        for a in shared_manvi_arms
                    )
                    if has_verified_manvi:
                        if base_manvi.get("attested") is not True:
                            provenance_reasons.append(
                                "baseline_manvi_unattested: baseline Manvi provenance is not backed by signed PRReviewAttestation"
                            )
                        if cand_manvi.get("attested") is not True:
                            provenance_reasons.append(
                                "candidate_manvi_unattested: candidate Manvi provenance is not backed by signed PRReviewAttestation"
                            )

                for side, info in (("baseline", base_manvi), ("candidate", cand_manvi)):
                    if info.get("mixed_endpoints"):
                        provenance_reasons.append(
                            f"{side}_mixed_endpoints: multiple distinct endpoints observed within one run"
                        )
                    if info.get("mixed_models"):
                        provenance_reasons.append(
                            f"{side}_mixed_models: multiple distinct model sets observed within one run"
                        )
                    if info.get("mixed_commits"):
                        provenance_reasons.append(
                            f"{side}_mixed_commits: multiple distinct Manvi commits observed within one run"
                        )

    reasons: list[str] = list(structural_reasons)

    if legacy_reasons:
        if allow_legacy_baseline or allow_provenance_mismatch:
            warnings.extend(legacy_reasons)
            overrides_applied.append(
                "allow_legacy_baseline" if allow_legacy_baseline else "allow_provenance_mismatch"
            )
        else:
            reasons.extend(legacy_reasons)

    if provenance_reasons:
        if allow_provenance_mismatch:
            warnings.extend(provenance_reasons)
            if "allow_provenance_mismatch" not in overrides_applied:
                overrides_applied.append("allow_provenance_mismatch")
        else:
            reasons.extend(provenance_reasons)

    binary_version_diffs = compute_binary_version_diffs(baseline_summary, candidate_summary)
    return {
        "compatible": len(reasons) == 0,
        "reasons": reasons,
        "warnings": warnings,
        "overrides_applied": overrides_applied,
        "binary_version_diffs": binary_version_diffs,
    }


def _summary_metadata(summary: dict[str, Any]) -> dict[str, Any]:
    return {
        "schema_version": summary.get("schema_version"),
        "corpus_version": summary.get("corpus_version"),
        "execution_mode": summary.get("execution_mode"),
        "generated_at": summary.get("generated_at"),
        "repeats": summary.get("repeats"),
        "provenance": summary.get("provenance"),
    }


def compare_summaries(
    baseline_summary: dict[str, Any],
    candidate_summary: dict[str, Any],
    *,
    n_boot: int = 2000,
    rng_seed: int = 0,
    allow_legacy_baseline: bool = False,
    allow_provenance_mismatch: bool = False,
    raise_on_incompatible: bool = True,
) -> dict[str, Any]:
    """Check compatibility and compute paired per-repeat deltas between two summary dicts."""
    compat = check_run_compatibility(
        baseline_summary,
        candidate_summary,
        allow_legacy_baseline=allow_legacy_baseline,
        allow_provenance_mismatch=allow_provenance_mismatch,
    )
    report: dict[str, Any] = {
        "compatible": compat["compatible"],
        "reasons": compat["reasons"],
        "warnings": compat["warnings"],
        "overrides_applied": compat["overrides_applied"],
        "baseline": _summary_metadata(baseline_summary),
        "candidate": _summary_metadata(candidate_summary),
        "binary_version_diffs": compat["binary_version_diffs"],
        "arms": {},
    }
    if not compat["compatible"]:
        if raise_on_incompatible:
            raise ProvenanceCompatibilityError(compat["reasons"], report)
        return report

    compute_arm_pair_deltas = _load_delta_estimator()
    base_arms = baseline_summary.get("arms") if isinstance(baseline_summary.get("arms"), dict) else {}
    cand_arms = candidate_summary.get("arms") if isinstance(candidate_summary.get("arms"), dict) else {}

    paired_arms: dict[str, Any] = {}
    for arm, cur in cand_arms.items():
        base = base_arms.get(arm)
        if not isinstance(cur, dict) or not isinstance(base, dict):
            continue
        if cur.get("status") != "verified" or base.get("status") != "verified":
            continue
        paired_arms[arm] = compute_arm_pair_deltas(cur, base, n_boot=n_boot, rng_seed=rng_seed)

    report["arms"] = paired_arms
    return report


def format_comparison_text(report: dict[str, Any]) -> str:
    """Format a comparison report as concise human-readable text."""
    lines: list[str] = []
    if not report.get("compatible"):
        lines.append("INCOMPATIBLE: paired comparison refused (fail-closed).")
        for reason in report.get("reasons") or []:
            lines.append(f"  - {reason}")
        return "\n".join(lines)

    lines.append("COMPATIBLE: paired comparison succeeded.")
    for warning in report.get("warnings") or []:
        lines.append(f"  warning: {warning}")
    overrides = report.get("overrides_applied") or []
    if overrides:
        lines.append(f"  overrides: {', '.join(overrides)}")

    diffs = report.get("binary_version_diffs") or {}
    if diffs:
        lines.append("\nBinary versions:")
        for name, info in diffs.items():
            b = info.get("baseline") or {}
            c = info.get("candidate") or {}
            tag = "CHANGED" if info.get("changed") else "same"
            lines.append(
                f"  - {name} [{tag}]: "
                f"baseline(version={b.get('version')}, commit={b.get('commit')}) -> "
                f"candidate(version={c.get('version')}, commit={c.get('commit')})"
            )

    arms = report.get("arms") or {}
    if not arms:
        lines.append("\nNo shared verified arms to compare.")
    else:
        lines.append("\nPaired deltas (candidate - baseline):")
        for arm, metrics in arms.items():
            lines.append(f"  {arm}:")
            for metric, stats in metrics.items():
                med = stats.get("median")
                lo = stats.get("ci_95_low")
                hi = stats.get("ci_95_high")
                lines.append(f"    {metric}: median={med:+.6f} (95% CI [{lo:+.6f}, {hi:+.6f}])")
    return "\n".join(lines)


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Compare two PR review benchmark summary.json artifacts with fail-closed provenance gating."
    )
    parser.add_argument("--baseline", type=Path, required=True, help="Path to baseline summary.json")
    parser.add_argument("--candidate", type=Path, required=True, help="Path to candidate summary.json")
    parser.add_argument("--n-boot", type=int, default=2000, help="Bootstrap resamples for 95%% CI (default: 2000)")
    parser.add_argument("--seed", type=int, default=20261215, help="Deterministic RNG seed (default: 20261215)")
    parser.add_argument(
        "--allow-legacy-baseline",
        action="store_true",
        help="Allow comparing against legacy summaries lacking provenance metadata",
    )
    parser.add_argument(
        "--allow-provenance-mismatch",
        action="store_true",
        help="Override provider/model/endpoint/attestation provenance mismatches (structural mismatches still fail closed)",
    )
    parser.add_argument("--json", action="store_true", help="Emit JSON report to stdout")
    parser.add_argument("--out", type=Path, default=None, help="Optional path to write JSON comparison report")
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    baseline_summary = json.loads(args.baseline.resolve().read_text(encoding="utf-8"))
    candidate_summary = json.loads(args.candidate.resolve().read_text(encoding="utf-8"))

    report = compare_summaries(
        baseline_summary,
        candidate_summary,
        n_boot=args.n_boot,
        rng_seed=args.seed,
        allow_legacy_baseline=args.allow_legacy_baseline,
        allow_provenance_mismatch=args.allow_provenance_mismatch,
        raise_on_incompatible=False,
    )

    if args.out is not None:
        out_path = args.out.resolve()
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")

    if args.json:
        sys.stdout.write(json.dumps(report, indent=2) + "\n")
    else:
        stream = sys.stdout if report["compatible"] else sys.stderr
        stream.write(format_comparison_text(report) + "\n")

    return 0 if report["compatible"] else 2


if __name__ == "__main__":
    raise SystemExit(main())
