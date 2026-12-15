#!/usr/bin/env python3
"""Reproducible PR-review finding precision, recall, and F1 benchmark harness.

Evaluates PR review findings against a fixed labeled diff corpus and reports
deterministic TP, FP, FN, precision, recall, F1, and per-category false-positive
counts.

Usage:
    python3 benchmarks/pr_review_precision_bench.py --mode compare --format json
    python3 benchmarks/pr_review_precision_bench.py --mode sarif_learnings --format summary
    python3 benchmarks/pr_review_precision_bench.py --predictions /path/to/preds.json
"""
from __future__ import annotations

import argparse
import json
import sys
from dataclasses import dataclass
from pathlib import Path
from typing import Any

DEFAULT_CORPUS_PATH = Path(__file__).resolve().parent / "corpus" / "pr_review_corpus.json"
DEFAULT_LINE_TOLERANCE = 3


@dataclass(frozen=True)
class CategoryMetrics:
    true_positives: int
    false_positives: int
    false_negatives: int
    precision: float
    recall: float
    f1: float

    def to_dict(self) -> dict[str, Any]:
        return {
            "true_positives": self.true_positives,
            "false_positives": self.false_positives,
            "false_negatives": self.false_negatives,
            "precision": self.precision,
            "recall": self.recall,
            "f1": self.f1,
        }


def compute_prf(tp: int, fp: int, fn: int) -> CategoryMetrics:
    precision = round(tp / (tp + fp), 4) if (tp + fp) > 0 else 1.0
    recall = round(tp / (tp + fn), 4) if (tp + fn) > 0 else 1.0
    f1 = (
        round((2.0 * precision * recall) / (precision + recall), 4)
        if (precision + recall) > 0.0
        else 0.0
    )
    return CategoryMetrics(
        true_positives=tp,
        false_positives=fp,
        false_negatives=fn,
        precision=precision,
        recall=recall,
        f1=f1,
    )


def load_corpus(path: Path = DEFAULT_CORPUS_PATH) -> dict[str, Any]:
    with path.open("r", encoding="utf-8") as f:
        data = json.load(f)
    if not isinstance(data, dict) or not isinstance(data.get("cases"), list):
        raise ValueError(f"invalid corpus format in {path}")
    return data


def build_builtin_predictions(corpus: dict[str, Any], mode: str) -> dict[str, list[dict[str, Any]]]:
    """Generate deterministic predictions for built-in evaluation modes.

    - `baseline`: static rubric predictions without SARIF ingestion or repo learnings.
    - `sarif_learnings`: merges deterministic external SARIF alerts and applies
      matching `.devcouncil/review_learnings.yaml` suppressions (never suppressing
      hard-safety categories).
    """
    if mode not in ("baseline", "sarif_learnings"):
        raise ValueError(f"unsupported mode: {mode}")

    preds_by_case: dict[str, list[dict[str, Any]]] = {}
    for case in corpus["cases"]:
        cid = case["id"]
        base_preds = [dict(p) for p in case.get("baseline_predictions", [])]

        if mode == "baseline":
            preds_by_case[cid] = base_preds
            continue

        suppressed_ids = {
            lrn["id"]
            for lrn in case.get("repo_learnings", [])
            if lrn.get("action", "suppress") == "suppress"
            and lrn.get("category") not in ("security_risk", "runner_hijack", "lean_tcb")
        }
        filtered: list[dict[str, Any]] = []
        seen_keys: set[tuple[str, int, str]] = set()
        for pred in base_preds:
            if pred.get("learning_id") in suppressed_ids:
                continue
            key = (pred["file"], int(pred.get("line", 0)), pred["category"])
            if key not in seen_keys:
                seen_keys.add(key)
                filtered.append(pred)

        for alert in case.get("sarif_alerts", []):
            key = (alert["file"], int(alert.get("line", 0)), alert["category"])
            if key not in seen_keys:
                seen_keys.add(key)
                filtered.append(
                    {
                        "file": alert["file"],
                        "line": int(alert.get("line", 0)),
                        "category": alert["category"],
                        "severity": alert.get("severity", "major"),
                        "summary": f"SARIF alert from {alert['tool']} ({alert['rule_id']})",
                    }
                )

        filtered.sort(key=lambda item: (item["file"], int(item.get("line", 0)), item["category"]))
        preds_by_case[cid] = filtered

    return preds_by_case


def score_predictions(
    corpus: dict[str, Any],
    predictions_by_case: dict[str, list[dict[str, Any]]],
    line_tolerance: int = DEFAULT_LINE_TOLERANCE,
) -> dict[str, Any]:
    """Score predictions against ground truth with deterministic greedy matching."""
    overall_tp = 0
    overall_fp = 0
    overall_fn = 0

    cat_counts: dict[str, list[int]] = {}  # category -> [tp, fp, fn]
    case_reports: list[dict[str, Any]] = []

    def bump(cat: str, idx: int) -> None:
        if cat not in cat_counts:
            cat_counts[cat] = [0, 0, 0]
        cat_counts[cat][idx] += 1

    for case in sorted(corpus["cases"], key=lambda c: c["id"]):
        cid = case["id"]
        gts = list(case.get("ground_truth", []))
        preds = list(predictions_by_case.get(cid, []))

        matched_gt: set[int] = set()
        case_tp = 0
        case_fp = 0

        for pred in preds:
            p_file = str(pred.get("file", "")).strip()
            p_line = int(pred.get("line", 0))
            p_cat = str(pred.get("category", "unknown")).strip().lower()

            match_idx = -1
            for gi, gt in enumerate(gts):
                if gi in matched_gt:
                    continue
                if (
                    str(gt.get("file", "")).strip() == p_file
                    and str(gt.get("category", "")).strip().lower() == p_cat
                    and abs(int(gt.get("line", 0)) - p_line) <= line_tolerance
                ):
                    match_idx = gi
                    break

            if match_idx >= 0:
                matched_gt.add(match_idx)
                case_tp += 1
                overall_tp += 1
                bump(p_cat, 0)
            else:
                case_fp += 1
                overall_fp += 1
                bump(p_cat, 1)

        case_fn = 0
        for gi, gt in enumerate(gts):
            if gi not in matched_gt:
                case_fn += 1
                overall_fn += 1
                bump(str(gt.get("category", "unknown")).strip().lower(), 2)

        case_reports.append(
            {
                "case_id": cid,
                "primary_category": case.get("primary_category", "unknown"),
                "ground_truth_count": len(gts),
                "predicted_count": len(preds),
                "true_positives": case_tp,
                "false_positives": case_fp,
                "false_negatives": case_fn,
            }
        )

    per_category = {
        cat: compute_prf(counts[0], counts[1], counts[2]).to_dict()
        for cat, counts in sorted(cat_counts.items())
    }
    fp_by_category = {cat: counts[1] for cat, counts in sorted(cat_counts.items())}

    return {
        "schema": "devcouncil.pr_review_precision_report/v1",
        "corpus_schema": corpus.get("schema", ""),
        "cases_evaluated": len(case_reports),
        "line_tolerance": line_tolerance,
        "overall": compute_prf(overall_tp, overall_fp, overall_fn).to_dict(),
        "false_positives_by_category": fp_by_category,
        "per_category": per_category,
        "cases": case_reports,
    }


def format_summary(report: dict[str, Any]) -> str:
    lines: list[str] = []
    if "comparison" in report:
        lines.append("PR Review Precision & Recall Benchmark (Comparison)")
        lines.append("=" * 56)
        for label in ("baseline", "sarif_learnings"):
            ov = report[label]["overall"]
            lines.append(
                f"{label:16s}  TP={ov['true_positives']:2d}  FP={ov['false_positives']:2d}  "
                f"FN={ov['false_negatives']:2d}  P={ov['precision']:.4f}  R={ov['recall']:.4f}  F1={ov['f1']:.4f}"
            )
        delta = report["comparison"]
        lines.append("-" * 56)
        lines.append(
            f"Delta (enhanced - baseline): dPrecision={delta['precision_delta']:+.4f}, "
            f"dRecall={delta['recall_delta']:+.4f}, dF1={delta['f1_delta']:+.4f}, "
            f"FP_reduced={delta['false_positives_reduced']:+d}"
        )
        return "\n".join(lines) + "\n"

    ov = report["overall"]
    lines.append(f"PR Review Precision & Recall Benchmark ({report['cases_evaluated']} cases)")
    lines.append("=" * 56)
    lines.append(
        f"Overall: TP={ov['true_positives']} FP={ov['false_positives']} FN={ov['false_negatives']} "
        f"Precision={ov['precision']:.4f} Recall={ov['recall']:.4f} F1={ov['f1']:.4f}"
    )
    lines.append("")
    lines.append("Per-category breakdown:")
    for cat, m in report["per_category"].items():
        lines.append(
            f"  {cat:16s} TP={m['true_positives']:2d} FP={m['false_positives']:2d} "
            f"FN={m['false_negatives']:2d} P={m['precision']:.4f} R={m['recall']:.4f} F1={m['f1']:.4f}"
        )
    return "\n".join(lines) + "\n"


def run_benchmark(
    corpus_path: Path = DEFAULT_CORPUS_PATH,
    mode: str = "compare",
    predictions_path: Path | None = None,
    line_tolerance: int = DEFAULT_LINE_TOLERANCE,
) -> dict[str, Any]:
    corpus = load_corpus(corpus_path)

    if predictions_path is not None:
        with predictions_path.open("r", encoding="utf-8") as f:
            raw_preds = json.load(f)
        if not isinstance(raw_preds, dict):
            raise ValueError("predictions file must map case_id -> list of finding dicts")
        return score_predictions(corpus, raw_preds, line_tolerance=line_tolerance)

    if mode == "compare":
        base_rep = score_predictions(
            corpus, build_builtin_predictions(corpus, "baseline"), line_tolerance=line_tolerance
        )
        enh_rep = score_predictions(
            corpus, build_builtin_predictions(corpus, "sarif_learnings"), line_tolerance=line_tolerance
        )
        return {
            "schema": "devcouncil.pr_review_precision_comparison/v1",
            "corpus_schema": corpus.get("schema", ""),
            "baseline": base_rep,
            "sarif_learnings": enh_rep,
            "comparison": {
                "precision_delta": round(
                    enh_rep["overall"]["precision"] - base_rep["overall"]["precision"], 4
                ),
                "recall_delta": round(
                    enh_rep["overall"]["recall"] - base_rep["overall"]["recall"], 4
                ),
                "f1_delta": round(enh_rep["overall"]["f1"] - base_rep["overall"]["f1"], 4),
                "false_positives_reduced": base_rep["overall"]["false_positives"]
                - enh_rep["overall"]["false_positives"],
            },
        }

    preds = build_builtin_predictions(corpus, mode)
    return score_predictions(corpus, preds, line_tolerance=line_tolerance)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Deterministic PR-review precision, recall, and F1 benchmark harness."
    )
    parser.add_argument(
        "--corpus",
        type=Path,
        default=DEFAULT_CORPUS_PATH,
        help="Path to labeled PR-review corpus JSON.",
    )
    parser.add_argument(
        "--mode",
        choices=("baseline", "sarif_learnings", "compare"),
        default="compare",
        help="Built-in evaluation mode (ignored when --predictions is given).",
    )
    parser.add_argument(
        "--predictions",
        type=Path,
        default=None,
        help="Optional external predictions JSON file mapping case_id -> findings list.",
    )
    parser.add_argument(
        "--line-tolerance",
        type=int,
        default=DEFAULT_LINE_TOLERANCE,
        help="Maximum line offset allowed when matching predicted findings to ground truth.",
    )
    parser.add_argument(
        "--format",
        choices=("json", "summary"),
        default="json",
        help="Stdout output format.",
    )
    parser.add_argument(
        "--out",
        type=Path,
        default=None,
        help="Optional path to write deterministic JSON report.",
    )
    args = parser.parse_args(argv)

    report = run_benchmark(
        corpus_path=args.corpus,
        mode=args.mode,
        predictions_path=args.predictions,
        line_tolerance=args.line_tolerance,
    )
    rendered_json = json.dumps(report, indent=2, sort_keys=True) + "\n"

    if args.out is not None:
        args.out.parent.mkdir(parents=True, exist_ok=True)
        args.out.write_text(rendered_json, encoding="utf-8")

    if args.format == "summary":
        sys.stdout.write(format_summary(report))
    else:
        sys.stdout.write(rendered_json)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
