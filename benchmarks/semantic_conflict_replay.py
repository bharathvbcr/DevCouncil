#!/usr/bin/env python3
"""Historical merge-commit replay benchmark for tiered semantic conflict scoring.

Runs `devmap-query`'s `conflict_replay_bench` example on real two-parent merge
commits (or loads a saved JSON capture) and computes:
  - Baseline 1-hop binary vs. tiered 2-hop precision, recall, and F1
  - Per-tier break rates (`critical`, `high`, `medium`, `low`, `none`)
  - Per-hop-distance break rates (`0`, `1`, `2`, `none`)
  - Ranking quality: Top-k precision (P@5, P@10, P@20), AUROC, and PR-AUC
  - Latency comparison (min, median, p95 microseconds and overhead ratio)
"""

from __future__ import annotations

import argparse
import json
import math
import statistics
import subprocess
import sys
from pathlib import Path
from typing import Any

TIERS_DESC = ("critical", "high", "medium", "low")


def percentile(values: list[int | float], p: float) -> float:
    if not values:
        return 0.0
    ordered = sorted(values)
    idx = (len(ordered) - 1) * p
    lo = math.floor(idx)
    hi = math.ceil(idx)
    if lo == hi:
        return float(ordered[lo])
    return float(ordered[lo] + (ordered[hi] - ordered[lo]) * (idx - lo))


def binary_metrics(y_true: list[bool], y_pred: list[bool]) -> dict[str, Any]:
    tp = sum(1 for t, p in zip(y_true, y_pred) if t and p)
    fp = sum(1 for t, p in zip(y_true, y_pred) if not t and p)
    fn = sum(1 for t, p in zip(y_true, y_pred) if t and not p)
    tn = sum(1 for t, p in zip(y_true, y_pred) if not t and not p)
    precision = tp / (tp + fp) if (tp + fp) > 0 else 0.0
    recall = tp / (tp + fn) if (tp + fn) > 0 else 0.0
    f1 = (2 * precision * recall / (precision + recall)) if (precision + recall) > 0 else 0.0
    fpr = fp / (fp + tn) if (fp + tn) > 0 else 0.0
    return {
        "tp": tp,
        "fp": fp,
        "fn": fn,
        "tn": tn,
        "precision": round(precision, 4),
        "recall": round(recall, 4),
        "f1": round(f1, 4),
        "fpr": round(fpr, 4),
    }


def compute_auroc(y_true: list[bool], scores: list[int | float]) -> float:
    positives = [s for t, s in zip(y_true, scores) if t]
    negatives = [s for t, s in zip(y_true, scores) if not t]
    if not positives or not negatives:
        return 0.0
    wins = 0.0
    for pos in positives:
        for neg in negatives:
            if pos > neg:
                wins += 1.0
            elif pos == neg:
                wins += 0.5
    return round(wins / (len(positives) * len(negatives)), 4)


def compute_pr_auc(y_true: list[bool], scores: list[int | float]) -> float:
    total_pos = sum(1 for t in y_true if t)
    if total_pos == 0:
        return 0.0
    # Deterministic tie handling: group identical scores together.
    unique_scores = sorted(set(scores), reverse=True)
    tp = 0
    fp = 0
    prev_recall = 0.0
    ap = 0.0
    for threshold in unique_scores:
        tp += sum(1 for t, s in zip(y_true, scores) if s == threshold and t)
        fp += sum(1 for t, s in zip(y_true, scores) if s == threshold and not t)
        recall = tp / total_pos
        precision = tp / (tp + fp) if (tp + fp) > 0 else 0.0
        ap += (recall - prev_recall) * precision
        prev_recall = recall
    return round(ap, 4)


def top_k_precision(records: list[dict[str, Any]], k: int) -> float | None:
    if not records or k <= 0:
        return None
    ranked = sorted(
        records,
        key=lambda r: (-int(r.get("scored_max_score", 0)), str(r.get("merge_sha", ""))),
    )
    top = ranked[: min(k, len(ranked))]
    hits = sum(1 for r in top if r.get("merge_break"))
    return round(hits / len(top), 4)


def summarize_replay(data: dict[str, Any]) -> dict[str, Any]:
    records: list[dict[str, Any]] = list(data.get("records", []))
    y_true = [bool(r["merge_break"]) for r in records]
    baseline_pred = [bool(r["baseline_has_conflicts"]) for r in records]
    scored_pred = [bool(r["scored_has_conflicts"]) for r in records]
    scores = [int(r["scored_max_score"]) for r in records]

    tier_break_rates: dict[str, dict[str, Any]] = {}
    for tier in (*TIERS_DESC, "none"):
        bucket = [
            r
            for r in records
            if (r.get("scored_max_tier") or "none") == tier
        ]
        breaks = sum(1 for r in bucket if r["merge_break"])
        tier_break_rates[tier] = {
            "count": len(bucket),
            "breaks": breaks,
            "break_rate": round(breaks / len(bucket), 4) if bucket else 0.0,
        }

    hop_break_rates: dict[str, dict[str, Any]] = {}
    for hop_key, hop_val in (("0", 0), ("1", 1), ("2", 2), ("none", None)):
        bucket = [r for r in records if r.get("scored_min_distance") == hop_val]
        breaks = sum(1 for r in bucket if r["merge_break"])
        hop_break_rates[hop_key] = {
            "count": len(bucket),
            "breaks": breaks,
            "break_rate": round(breaks / len(bucket), 4) if bucket else 0.0,
        }

    tier_rank = {"critical": 4, "high": 3, "medium": 2, "low": 1, None: 0}
    operating_points: dict[str, dict[str, Any]] = {}
    for min_tier in TIERS_DESC:
        thresh = tier_rank[min_tier]
        pred = [tier_rank.get(r.get("scored_max_tier"), 0) >= thresh for r in records]
        operating_points[f">={min_tier}"] = binary_metrics(y_true, pred)

    base_lat = [int(r["baseline_latency_us"]) for r in records]
    scored_lat = [int(r["scored_latency_us"]) for r in records]
    base_med = statistics.median(base_lat) if base_lat else 0.0
    scored_med = statistics.median(scored_lat) if scored_lat else 0.0
    overhead_ratio = round(scored_med / base_med, 3) if base_med > 0 else 0.0

    return {
        "repo": data.get("repo", ""),
        "commits_evaluated": len(records),
        "ground_truth_breaks": sum(1 for t in y_true if t),
        "ground_truth_textual_conflicts": sum(1 for r in records if r["textual_conflict"]),
        "ground_truth_semantic_resolutions": sum(1 for r in records if r["semantic_resolution"]),
        "baseline_1hop": binary_metrics(y_true, baseline_pred),
        "tiered_2hop_any": binary_metrics(y_true, scored_pred),
        "tiered_operating_points": operating_points,
        "tier_break_rates": tier_break_rates,
        "hop_break_rates": hop_break_rates,
        "ranking": {
            "auroc": compute_auroc(y_true, scores),
            "pr_auc": compute_pr_auc(y_true, scores),
            "precision_at_5": top_k_precision(records, 5),
            "precision_at_10": top_k_precision(records, 10),
            "precision_at_20": top_k_precision(records, 20),
        },
        "latency_us": {
            "baseline_min": min(base_lat) if base_lat else 0,
            "baseline_median": round(base_med, 1),
            "baseline_p95": round(percentile(base_lat, 0.95), 1),
            "scored_min": min(scored_lat) if scored_lat else 0,
            "scored_median": round(scored_med, 1),
            "scored_p95": round(percentile(scored_lat, 0.95), 1),
            "median_overhead_ratio": overhead_ratio,
        },
        "budget_exhausted_commits": sum(
            1 for r in records if r.get("scored_budget_exhausted")
        ),
    }


def format_markdown(summary: dict[str, Any]) -> str:
    lines = [
        f"## Historical Merge-Commit Replay Summary ({summary['commits_evaluated']} commits)",
        "",
        f"- Ground-truth merge breaks: **{summary['ground_truth_breaks']}** "
        f"({summary['ground_truth_textual_conflicts']} textual conflicts, "
        f"{summary['ground_truth_semantic_resolutions']} semantic resolutions)",
        f"- Ranking quality: AUROC = **{summary['ranking']['auroc']:.4f}**, "
        f"PR-AUC = **{summary['ranking']['pr_auc']:.4f}**, "
        f"P@5 = **{summary['ranking']['precision_at_5']}**, "
        f"P@10 = **{summary['ranking']['precision_at_10']}**, "
        f"P@20 = **{summary['ranking']['precision_at_20']}**",
        f"- Median latency: baseline **{summary['latency_us']['baseline_median']} us** vs. "
        f"scored **{summary['latency_us']['scored_median']} us** "
        f"({summary['latency_us']['median_overhead_ratio']}x)",
        "",
        "### Tier-Level Break Rates",
        "",
        "| Max Tier | Commits | Merge Breaks | Break Rate |",
        "|---|---:|---:|---:|",
    ]
    for tier in (*TIERS_DESC, "none"):
        row = summary["tier_break_rates"][tier]
        lines.append(
            f"| `{tier}` | {row['count']} | {row['breaks']} | {row['break_rate']:.1%} |"
        )

    lines.extend(
        [
            "",
            "### Operating Points (Baseline 1-hop vs. Tiered 2-hop)",
            "",
            "| Operating Point | TP | FP | FN | TN | Precision | Recall | F1 |",
            "|---|---:|---:|---:|---:|---:|---:|---:|",
        ]
    )
    b = summary["baseline_1hop"]
    lines.append(
        f"| Baseline (1-hop binary) | {b['tp']} | {b['fp']} | {b['fn']} | {b['tn']} "
        f"| {b['precision']:.3f} | {b['recall']:.3f} | {b['f1']:.3f} |"
    )
    for op in (">=critical", ">=high", ">=medium", ">=low"):
        m = summary["tiered_operating_points"][op]
        lines.append(
            f"| Tiered (`{op}`) | {m['tp']} | {m['fp']} | {m['fn']} | {m['tn']} "
            f"| {m['precision']:.3f} | {m['recall']:.3f} | {m['f1']:.3f} |"
        )
    return "\n".join(lines)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo", default=".", help="Path to git repository to replay")
    parser.add_argument("--limit", type=int, default=60, help="Max merge commits to evaluate")
    parser.add_argument("--scan", type=int, default=250, help="Max recent merges to scan")
    parser.add_argument("--max-files", type=int, default=80, help="Max files indexed per base commit")
    parser.add_argument("--input", type=Path, help="Load an existing replay JSON instead of running cargo")
    parser.add_argument("--raw-out", type=Path, help="Save raw per-commit replay JSON")
    parser.add_argument("--summary-out", type=Path, help="Save computed summary JSON")
    args = parser.parse_args()

    if args.input:
        data = json.loads(args.input.read_text(encoding="utf-8"))
    else:
        repo_root = Path(args.repo).resolve()
        rust_dir = Path(__file__).resolve().parent.parent / "rust"
        cmd = [
            "cargo",
            "run",
            "--release",
            "--locked",
            "-p",
            "devmap-query",
            "--example",
            "conflict_replay_bench",
            "--",
            "--repo",
            str(repo_root),
            "--limit",
            str(args.limit),
            "--scan",
            str(args.scan),
            "--max-files",
            str(args.max_files),
        ]
        if args.raw_out:
            cmd.extend(["--out", str(args.raw_out.resolve())])
        proc = subprocess.run(cmd, cwd=rust_dir, capture_output=True, text=True, check=False)
        if proc.returncode != 0:
            sys.stderr.write(proc.stderr)
            return proc.returncode
        if args.raw_out:
            data = json.loads(args.raw_out.read_text(encoding="utf-8"))
        else:
            data = json.loads(proc.stdout)

    summary = summarize_replay(data)
    if args.summary_out:
        args.summary_out.parent.mkdir(parents=True, exist_ok=True)
        args.summary_out.write_text(json.dumps(summary, indent=2) + "\n", encoding="utf-8")

    print(format_markdown(summary))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
