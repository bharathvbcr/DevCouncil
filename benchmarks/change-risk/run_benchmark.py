#!/usr/bin/env python3
"""Offline temporal benchmark runner for per-repo change-risk scoring.

Evaluates a shallow per-repo GBDT ensemble (depth <= 3, capped trees) against:
- Diff-size baseline (`diff_loc`)
- Hardcoded `rust/devmap-query/src/merge_queue.rs:L647-L659` weights
- Hardcoded `rust/devmap-analyze/src/graph_intel.rs:L547-L570` hotspot formula
- Linear ablation (L2-regularized logistic regression)

across repeated rolling temporal splits on `BurntSushi/ripgrep`, `uber-go/zap`,
and `colinhacks/zod` from `benchmarks/accuracy/corpus.json`.
"""
from __future__ import annotations

import argparse
import json
from pathlib import Path
import statistics
import sys
import time
from typing import Any

sys.path.insert(0, str(Path(__file__).resolve().parent))
from extract_dataset import (
    COMMIT_CAP,
    extract_repo_dataset,
    label_for_split,
    validate_non_owner_repo,
)
from metrics import (
    metric_pr_auc,
    metric_recall_20pct_loc,
    paired_bootstrap_ci,
    pr_auc,
    recall_at_20pct_loc,
)
from model import (
    CANONICAL_FEATURES,
    DEFAULT_MIN_LABELED_FIXES,
    LinearLogisticAblation,
    ShallowGBDT,
    extract_matrix,
    score_diff_size,
    score_graph_intel_hotspot,
    score_merge_queue_heuristic,
)

DEFAULT_BOOTSTRAP_RESAMPLES = 2_000
DEFAULT_BOOTSTRAP_SEED = 20261217
DEFAULT_SPLIT_FRACTIONS = (0.40, 0.50, 0.60, 0.70, 0.80)


def build_temporal_splits(
    commits: list[dict[str, Any]],
    fractions: tuple[float, ...] = DEFAULT_SPLIT_FRACTIONS,
    window_fraction: float = 0.15,
) -> list[tuple[list[dict[str, Any]], list[dict[str, Any]], int]]:
    """Build expanding-window rolling temporal splits (train, test, split_timestamp)."""
    n = len(commits)
    if n < 20:
        return []
    win = max(10, int(round(n * window_fraction)))
    splits: list[tuple[list[dict[str, Any]], list[dict[str, Any]], int]] = []
    for frac in fractions:
        split_idx = int(round(n * frac))
        if split_idx < 10 or split_idx >= n - 5:
            continue
        test_end = min(n, split_idx + win)
        train_rows = commits[:split_idx]
        test_rows = commits[split_idx:test_end]
        if not test_rows:
            continue
        split_ts = int(test_rows[0]["timestamp"])
        splits.append((train_rows, test_rows, split_ts))
    return splits


def evaluate_repo_dataset(
    dataset: dict[str, Any],
    n_resamples: int = DEFAULT_BOOTSTRAP_RESAMPLES,
    seed: int = DEFAULT_BOOTSTRAP_SEED,
    min_labeled_fixes: int = DEFAULT_MIN_LABELED_FIXES,
) -> dict[str, Any]:
    commits = dataset["commits"]
    splits = build_temporal_splits(commits)

    pooled_y: list[int] = []
    pooled_loc: list[float] = []
    pooled_scores: dict[str, list[float]] = {
        "gbdt": [],
        "linear_ablation": [],
        "diff_size": [],
        "merge_queue_heuristic": [],
        "graph_intel_hotspot": [],
    }
    fold_reports: list[dict[str, Any]] = []
    train_pr_aucs: list[float] = []
    test_pr_aucs: list[float] = []
    fit_times_ms: list[float] = []
    cold_start_folds = 0
    latest_sidecar: dict[str, Any] | None = None

    for fold_idx, (train_rows, test_rows, split_ts) in enumerate(splits):
        # Strictly mask training labels so future fixes after `split_ts` never leak.
        y_train = [label_for_split(r, split_ts, is_train=True) for r in train_rows]
        y_test = [label_for_split(r, split_ts, is_train=False) for r in test_rows]
        X_train = extract_matrix(train_rows, CANONICAL_FEATURES)
        X_test = extract_matrix(test_rows, CANONICAL_FEATURES)
        test_loc = [max(1.0, float(r["features"]["diff_loc"])) for r in test_rows]

        t0 = time.perf_counter()
        gbdt = ShallowGBDT(
            n_trees=32,
            max_depth=3,
            learning_rate=0.08,
            min_leaf=8,
            reg_lambda=5.0,
            min_gain=0.05,
            min_labeled_fixes=min_labeled_fixes,
        ).fit(X_train, y_train, CANONICAL_FEATURES)
        fit_ms = (time.perf_counter() - t0) * 1000.0
        fit_times_ms.append(fit_ms)

        is_cold = gbdt.is_cold_start()
        if is_cold:
            cold_start_folds += 1
            # Cold-start safe fallback: mirror heuristic/diff-size ranking.
            gbdt_test_scores = score_merge_queue_heuristic(test_rows)
            gbdt_train_scores = score_merge_queue_heuristic(train_rows)
        else:
            gbdt_test_scores = gbdt.predict_proba(X_test)
            gbdt_train_scores = gbdt.predict_proba(X_train)

        linear = LinearLogisticAblation(lr=0.1, l2=2.0, epochs=120).fit(X_train, y_train)
        linear_test_scores = linear.predict_proba(X_test)
        diff_scores = score_diff_size(test_rows)
        mq_scores = score_merge_queue_heuristic(test_rows)
        gi_scores = score_graph_intel_hotspot(test_rows)

        fold_train_ap = pr_auc(y_train, gbdt_train_scores)
        fold_test_ap = pr_auc(y_test, gbdt_test_scores)
        if not is_cold:
            train_pr_aucs.append(fold_train_ap)
            test_pr_aucs.append(fold_test_ap)

        fold_reports.append(
            {
                "fold": fold_idx,
                "train_commits": len(train_rows),
                "train_labeled_fixes": sum(y_train),
                "test_commits": len(test_rows),
                "test_labeled_defects": sum(y_test),
                "cold_start": is_cold,
                "fit_wall_ms": round(fit_ms, 2),
                "n_trees_fitted": len(gbdt.trees),
                "train_pr_auc": round(fold_train_ap, 4),
                "test_pr_auc": round(fold_test_ap, 4),
                "test_recall_20pct_loc": round(recall_at_20pct_loc(y_test, gbdt_test_scores, test_loc), 4),
                "diff_size_pr_auc": round(pr_auc(y_test, diff_scores), 4),
                "merge_queue_pr_auc": round(pr_auc(y_test, mq_scores), 4),
                "graph_intel_pr_auc": round(pr_auc(y_test, gi_scores), 4),
                "linear_pr_auc": round(pr_auc(y_test, linear_test_scores), 4),
            }
        )

        pooled_y.extend(y_test)
        pooled_loc.extend(test_loc)
        pooled_scores["gbdt"].extend(gbdt_test_scores)
        pooled_scores["linear_ablation"].extend(linear_test_scores)
        pooled_scores["diff_size"].extend(diff_scores)
        pooled_scores["merge_queue_heuristic"].extend(mq_scores)
        pooled_scores["graph_intel_hotspot"].extend(gi_scores)

        latest_sidecar = gbdt.to_sidecar_dict(
            model_id=f"{dataset['repo_name']}-fold-{fold_idx}",
            repo_id=dataset["repo_slug"],
            trained_at_commit=train_rows[-1]["sha"],
        )

    arms_summary = {}
    for arm, scores in pooled_scores.items():
        arms_summary[arm] = {
            "pr_auc": round(pr_auc(pooled_y, scores), 4),
            "recall_20pct_loc": round(recall_at_20pct_loc(pooled_y, scores, pooled_loc), 4),
        }

    comparisons = {}
    for baseline in ("diff_size", "merge_queue_heuristic", "graph_intel_hotspot", "linear_ablation"):
        comparisons[f"gbdt_vs_{baseline}"] = {
            "pr_auc": paired_bootstrap_ci(
                pooled_y,
                pooled_scores["gbdt"],
                pooled_scores[baseline],
                pooled_loc,
                metric_pr_auc,
                n_resamples=n_resamples,
                seed=seed,
            ),
            "recall_20pct_loc": paired_bootstrap_ci(
                pooled_y,
                pooled_scores["gbdt"],
                pooled_scores[baseline],
                pooled_loc,
                metric_recall_20pct_loc,
                n_resamples=n_resamples,
                seed=seed,
            ),
        }

    mean_train_ap = statistics.mean(train_pr_aucs) if train_pr_aucs else 0.0
    mean_test_ap = statistics.mean(test_pr_aucs) if test_pr_aucs else 0.0

    return {
        "repo_name": dataset["repo_name"],
        "repo_slug": dataset["repo_slug"],
        "pinned_commit": dataset["pinned_commit"],
        "total_commits": dataset["total_commits"],
        "labeled_defective_commits": dataset["labeled_defective_commits"],
        "defect_rate": round(dataset["labeled_defective_commits"] / max(1, dataset["total_commits"]), 4),
        "n_folds": len(fold_reports),
        "cold_start_folds": cold_start_folds,
        "cold_start_rate": round(cold_start_folds / max(1, len(fold_reports)), 4),
        "pooled_test_instances": len(pooled_y),
        "pooled_test_positives": sum(pooled_y),
        "mean_fit_wall_ms": round(statistics.mean(fit_times_ms), 2) if fit_times_ms else 0.0,
        "max_fit_wall_ms": round(max(fit_times_ms), 2) if fit_times_ms else 0.0,
        "overfitting_diagnostics": {
            "mean_train_pr_auc": round(mean_train_ap, 4),
            "mean_test_pr_auc": round(mean_test_ap, 4),
            "train_minus_test_gap": round(mean_train_ap - mean_test_ap, 4),
        },
        "arms": arms_summary,
        "paired_bootstrap": comparisons,
        "folds": fold_reports,
        "_pooled_raw": {
            "y": pooled_y,
            "loc": pooled_loc,
            "scores": pooled_scores,
        },
        "_latest_sidecar": latest_sidecar,
    }


def main() -> int:
    parser = argparse.ArgumentParser(description="Offline per-repo change-risk benchmark runner")
    parser.add_argument("--corpus", required=True, type=Path, help="Path to corpus.json")
    parser.add_argument("--repos-dir", required=True, type=Path, help="Directory containing cloned repos")
    parser.add_argument("--out", required=True, type=Path, help="Output directory for results & sidecars")
    parser.add_argument("--commit-cap", type=int, default=COMMIT_CAP, help="Max commits per repo (<= 2000)")
    parser.add_argument("--resamples", type=int, default=DEFAULT_BOOTSTRAP_RESAMPLES)
    parser.add_argument("--seed", type=int, default=DEFAULT_BOOTSTRAP_SEED)
    args = parser.parse_args()

    corpus = json.loads(args.corpus.read_text(encoding="utf-8"))
    args.out.mkdir(parents=True, exist_ok=True)

    repo_reports: list[dict[str, Any]] = []
    all_y: list[int] = []
    all_loc: list[float] = []
    all_scores: dict[str, list[float]] = {
        "gbdt": [],
        "linear_ablation": [],
        "diff_size": [],
        "merge_queue_heuristic": [],
        "graph_intel_hotspot": [],
    }

    for spec in corpus["repositories"]:
        repo_name = spec["name"]
        repo_slug = spec["repo"]
        pinned_commit = spec["pinned_commit"]
        extensions = tuple(spec.get("extensions", []))
        validate_non_owner_repo(repo_name, repo_slug)

        repo_dir = args.repos_dir / repo_name
        if not repo_dir.is_dir():
            raise FileNotFoundError(f"missing cloned repository at {repo_dir}")

        t_ext = time.perf_counter()
        dataset = extract_repo_dataset(
            repo_path=repo_dir,
            repo_name=repo_name,
            repo_slug=repo_slug,
            pinned_commit=pinned_commit,
            extensions=extensions,
            commit_cap=min(args.commit_cap, COMMIT_CAP),
            checkout_pinned=True,
        )
        extract_s = time.perf_counter() - t_ext

        eval_report = evaluate_repo_dataset(
            dataset=dataset,
            n_resamples=args.resamples,
            seed=args.seed,
        )
        eval_report["extract_wall_s"] = round(extract_s, 2)

        raw = eval_report.pop("_pooled_raw")
        sidecar = eval_report.pop("_latest_sidecar")
        if sidecar is not None:
            sidecar_path = args.out / f"{repo_name}.change-risk-model.v1.json"
            sidecar_path.write_text(json.dumps(sidecar, indent=2) + "\n", encoding="utf-8")
            eval_report["sidecar_bytes"] = sidecar_path.stat().st_size

        all_y.extend(raw["y"])
        all_loc.extend(raw["loc"])
        for arm in all_scores:
            all_scores[arm].extend(raw["scores"][arm])

        repo_reports.append(eval_report)
        print(
            f"[{repo_slug}] commits={eval_report['total_commits']} "
            f"defective={eval_report['labeled_defective_commits']} "
            f"extract={extract_s:.1f}s fit_mean={eval_report['mean_fit_wall_ms']:.1f}ms "
            f"GBDT PR-AUC={eval_report['arms']['gbdt']['pr_auc']:.4f} "
            f"vs diff={eval_report['arms']['diff_size']['pr_auc']:.4f} "
            f"vs mq={eval_report['arms']['merge_queue_heuristic']['pr_auc']:.4f}"
        )

    pooled_arms = {
        arm: {
            "pr_auc": round(pr_auc(all_y, scores), 4),
            "recall_20pct_loc": round(recall_at_20pct_loc(all_y, scores, all_loc), 4),
        }
        for arm, scores in all_scores.items()
    }
    pooled_bootstrap = {}
    for baseline in ("diff_size", "merge_queue_heuristic", "graph_intel_hotspot", "linear_ablation"):
        pooled_bootstrap[f"gbdt_vs_{baseline}"] = {
            "pr_auc": paired_bootstrap_ci(
                all_y,
                all_scores["gbdt"],
                all_scores[baseline],
                all_loc,
                metric_pr_auc,
                n_resamples=args.resamples,
                seed=args.seed,
            ),
            "recall_20pct_loc": paired_bootstrap_ci(
                all_y,
                all_scores["gbdt"],
                all_scores[baseline],
                all_loc,
                metric_recall_20pct_loc,
                n_resamples=args.resamples,
                seed=args.seed,
            ),
        }

    summary = {
        "schema_version": 1,
        "corpus": str(args.corpus),
        "commit_cap": min(args.commit_cap, COMMIT_CAP),
        "bootstrap_resamples": args.resamples,
        "bootstrap_seed": args.seed,
        "repositories": repo_reports,
        "pooled": {
            "total_test_instances": len(all_y),
            "total_test_positives": sum(all_y),
            "arms": pooled_arms,
            "paired_bootstrap": pooled_bootstrap,
        },
    }

    summary_path = args.out / "summary.json"
    summary_path.write_text(json.dumps(summary, indent=2) + "\n", encoding="utf-8")
    print(f"Wrote benchmark summary to {summary_path}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
