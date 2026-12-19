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
    apply_graph_snapshot_to_rows,
    build_devmap_csr_snapshot_metrics,
    extract_repo_dataset,
    label_for_split,
    resolve_devmap_binary,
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
OVERFITTING_GAP_CEILING = 0.05
REQUIRED_BASELINES = ("diff_size", "merge_queue_heuristic", "linear_ablation")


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


def materialize_fold_aligned_splits(
    dataset: dict[str, Any],
    repo_path: Path | None = None,
    extensions: tuple[str, ...] = (),
    devmap_bin: Path | str | None = None,
    use_fold_snapshots: bool = True,
) -> list[dict[str, Any]]:
    """Build temporal splits with optional fold-aligned DevMap CSR graph snapshots."""
    splits = build_temporal_splits(dataset["commits"])
    materialized: list[dict[str, Any]] = []
    for fold_idx, (train_rows, test_rows, split_ts) in enumerate(splits):
        snapshot_sha = train_rows[-1]["sha"]
        graph_source = "pinned_head_static"
        if use_fold_snapshots and repo_path is not None:
            graph_metrics, graph_source = build_devmap_csr_snapshot_metrics(
                repo_path=repo_path,
                snapshot_sha=snapshot_sha,
                extensions=extensions,
                devmap_bin=devmap_bin,
            )
            train_fold = apply_graph_snapshot_to_rows(train_rows, graph_metrics)
            test_fold = apply_graph_snapshot_to_rows(test_rows, graph_metrics)
        else:
            train_fold = train_rows
            test_fold = test_rows
        materialized.append(
            {
                "fold": fold_idx,
                "snapshot_sha": snapshot_sha,
                "graph_source": graph_source,
                "split_ts": split_ts,
                "train_rows": train_fold,
                "test_rows": test_fold,
            }
        )
    return materialized


def fit_cross_repo_prior(
    donor_folds: list[dict[str, Any]],
    objective: str = "effort_normalized",
    max_depth: int = 1,
    n_trees: int = 16,
    learning_rate: float = 0.05,
    min_leaf: int = 20,
    reg_lambda: float = 25.0,
    min_gain: float = 1e-4,
    min_labeled_fixes: int = DEFAULT_MIN_LABELED_FIXES,
) -> ShallowGBDT | None:
    """Train a leave-one-repo-out cross-repo prior from donor repositories' masked training folds."""
    X_pool: list[list[float]] = []
    y_pool: list[int] = []
    loc_pool: list[float] = []
    for fold in donor_folds:
        train_rows = fold["train_rows"]
        split_ts = fold["split_ts"]
        X_pool.extend(extract_matrix(train_rows, CANONICAL_FEATURES))
        y_pool.extend(label_for_split(r, split_ts, is_train=True) for r in train_rows)
        loc_pool.extend(max(1.0, float(r["features"]["diff_loc"])) for r in train_rows)
    if not X_pool or sum(y_pool) < min_labeled_fixes:
        return None
    prior = ShallowGBDT(
        n_trees=n_trees,
        max_depth=max_depth,
        learning_rate=learning_rate,
        min_leaf=min_leaf,
        reg_lambda=reg_lambda,
        min_gain=min_gain,
        min_labeled_fixes=min_labeled_fixes,
        objective=objective,
    ).fit(X_pool, y_pool, CANONICAL_FEATURES, diff_loc=loc_pool)
    return None if prior.is_cold_start() else prior


def evaluate_repo_dataset(
    dataset: dict[str, Any],
    n_resamples: int = DEFAULT_BOOTSTRAP_RESAMPLES,
    seed: int = DEFAULT_BOOTSTRAP_SEED,
    min_labeled_fixes: int = DEFAULT_MIN_LABELED_FIXES,
    fold_splits: list[dict[str, Any]] | None = None,
    donor_folds_by_idx: dict[int, list[dict[str, Any]]] | None = None,
    objective: str = "effort_normalized",
    max_depth: int = 1,
    prior_trees: int = 16,
    residual_trees: int = 8,
    learning_rate: float = 0.05,
    min_leaf: int = 20,
    reg_lambda: float = 25.0,
    min_gain: float = 1e-4,
) -> dict[str, Any]:
    if fold_splits is None:
        fold_splits = materialize_fold_aligned_splits(dataset, use_fold_snapshots=False)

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
    graph_sources: set[str] = set()

    for fold_info in fold_splits:
        fold_idx = fold_info["fold"]
        train_rows = fold_info["train_rows"]
        test_rows = fold_info["test_rows"]
        split_ts = fold_info["split_ts"]
        graph_sources.add(fold_info["graph_source"])

        # Strictly mask training labels so future fixes after `split_ts` never leak.
        y_train = [label_for_split(r, split_ts, is_train=True) for r in train_rows]
        y_test = [label_for_split(r, split_ts, is_train=False) for r in test_rows]
        X_train = extract_matrix(train_rows, CANONICAL_FEATURES)
        X_test = extract_matrix(test_rows, CANONICAL_FEATURES)
        train_loc = [max(1.0, float(r["features"]["diff_loc"])) for r in train_rows]
        test_loc = [max(1.0, float(r["features"]["diff_loc"])) for r in test_rows]

        t0 = time.perf_counter()
        prior_model: ShallowGBDT | None = None
        if donor_folds_by_idx and fold_idx in donor_folds_by_idx:
            prior_model = fit_cross_repo_prior(
                donor_folds=donor_folds_by_idx[fold_idx],
                objective=objective,
                max_depth=max_depth,
                n_trees=prior_trees,
                learning_rate=learning_rate,
                min_leaf=min_leaf,
                reg_lambda=reg_lambda,
                min_gain=min_gain,
                min_labeled_fixes=min_labeled_fixes,
            )

        gbdt = ShallowGBDT(
            n_trees=residual_trees if prior_model is not None else max(prior_trees, residual_trees),
            max_depth=max_depth,
            learning_rate=learning_rate,
            min_leaf=min_leaf,
            reg_lambda=reg_lambda,
            min_gain=min_gain,
            min_labeled_fixes=min_labeled_fixes,
            objective=objective,
        ).fit(
            X_train,
            y_train,
            CANONICAL_FEATURES,
            diff_loc=train_loc,
            prior_model=prior_model,
        )
        fit_ms = (time.perf_counter() - t0) * 1000.0
        fit_times_ms.append(fit_ms)

        is_cold = gbdt.is_cold_start()
        if is_cold:
            cold_start_folds += 1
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
                "snapshot_sha": fold_info["snapshot_sha"],
                "graph_source": fold_info["graph_source"],
                "used_cross_repo_prior": gbdt.used_cross_repo_prior,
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
            model_id=f"{dataset['repo_name']}-trial2-fold-{fold_idx}",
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
        "graph_sources": sorted(graph_sources),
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


def compute_binary_verdict(
    repo_reports: list[dict[str, Any]],
    pooled_bootstrap: dict[str, dict[str, dict[str, Any]]],
) -> dict[str, Any]:
    """Enforce binary Trial 2 graduation-or-drop gate."""
    failed_gates: list[str] = []
    for baseline in REQUIRED_BASELINES:
        comp = pooled_bootstrap.get(f"gbdt_vs_{baseline}", {})
        if not comp.get("pr_auc", {}).get("clears_zero", False):
            failed_gates.append(f"pooled_pr_auc_vs_{baseline}")
        if not comp.get("recall_20pct_loc", {}).get("clears_zero", False):
            failed_gates.append(f"pooled_recall_20pct_loc_vs_{baseline}")
    for rep in repo_reports:
        gap = rep["overfitting_diagnostics"]["train_minus_test_gap"]
        if gap >= OVERFITTING_GAP_CEILING:
            failed_gates.append(f"overfitting_gap_{rep['repo_name']}({gap:+.4f}>={OVERFITTING_GAP_CEILING})")
    return {
        "decision": "adopt" if not failed_gates else "drop",
        "passed": len(failed_gates) == 0,
        "failed_gates": failed_gates,
    }


def main() -> int:
    parser = argparse.ArgumentParser(description="Offline change-risk benchmark runner (Trial 2)")
    parser.add_argument("--corpus", required=True, type=Path, help="Path to corpus.json")
    parser.add_argument("--repos-dir", required=True, type=Path, help="Directory containing cloned repos")
    parser.add_argument("--out", required=True, type=Path, help="Output directory for results & sidecars")
    parser.add_argument("--devmap-bin", type=Path, default=None, help="Path to compiled devmap binary")
    parser.add_argument("--commit-cap", type=int, default=COMMIT_CAP, help="Max commits per repo (<= 2000)")
    parser.add_argument("--resamples", type=int, default=DEFAULT_BOOTSTRAP_RESAMPLES)
    parser.add_argument("--seed", type=int, default=DEFAULT_BOOTSTRAP_SEED)
    parser.add_argument(
        "--objective",
        choices=("effort_normalized", "binary_logloss"),
        default="effort_normalized",
    )
    parser.add_argument("--max-depth", type=int, default=1, choices=(1, 2, 3))
    parser.add_argument("--prior-trees", type=int, default=16)
    parser.add_argument("--residual-trees", type=int, default=8)
    parser.add_argument("--learning-rate", type=float, default=0.05)
    parser.add_argument("--min-leaf", type=int, default=20)
    parser.add_argument("--reg-lambda", type=float, default=25.0)
    parser.add_argument("--min-gain", type=float, default=1e-4)
    parser.add_argument("--no-cross-repo-prior", action="store_true")
    parser.add_argument("--no-fold-snapshots", action="store_true")
    args = parser.parse_args()

    corpus = json.loads(args.corpus.read_text(encoding="utf-8"))
    args.out.mkdir(parents=True, exist_ok=True)
    devmap_bin = resolve_devmap_binary(args.devmap_bin)

    # Pass 1: Extract datasets and materialize fold-aligned DevMap CSR graph snapshots.
    extracted: list[dict[str, Any]] = []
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
        fold_splits = materialize_fold_aligned_splits(
            dataset=dataset,
            repo_path=repo_dir,
            extensions=extensions,
            devmap_bin=devmap_bin,
            use_fold_snapshots=not args.no_fold_snapshots,
        )
        extract_s = time.perf_counter() - t_ext
        extracted.append(
            {
                "repo_name": repo_name,
                "repo_slug": repo_slug,
                "dataset": dataset,
                "fold_splits": fold_splits,
                "extract_s": extract_s,
            }
        )

    # Pass 2: Evaluate each repository with leave-one-repo-out cross-repo prior + shrink-to-prior.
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

    for item in extracted:
        repo_name = item["repo_name"]
        repo_slug = item["repo_slug"]
        donor_folds_by_idx: dict[int, list[dict[str, Any]]] | None = None
        if not args.no_cross_repo_prior and len(extracted) > 1:
            donor_folds_by_idx = {}
            for fold_info in item["fold_splits"]:
                fidx = fold_info["fold"]
                donors: list[dict[str, Any]] = []
                for other in extracted:
                    if other["repo_name"] == repo_name:
                        continue
                    for other_fold in other["fold_splits"]:
                        if other_fold["fold"] == fidx:
                            donors.append(other_fold)
                            break
                donor_folds_by_idx[fidx] = donors

        eval_report = evaluate_repo_dataset(
            dataset=item["dataset"],
            n_resamples=args.resamples,
            seed=args.seed,
            fold_splits=item["fold_splits"],
            donor_folds_by_idx=donor_folds_by_idx,
            objective=args.objective,
            max_depth=args.max_depth,
            prior_trees=args.prior_trees,
            residual_trees=args.residual_trees,
            learning_rate=args.learning_rate,
            min_leaf=args.min_leaf,
            reg_lambda=args.reg_lambda,
            min_gain=args.min_gain,
        )
        eval_report["extract_wall_s"] = round(item["extract_s"], 2)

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
            f"graph={','.join(eval_report['graph_sources'])} "
            f"extract={item['extract_s']:.1f}s fit_mean={eval_report['mean_fit_wall_ms']:.1f}ms "
            f"gap={eval_report['overfitting_diagnostics']['train_minus_test_gap']:+.4f} "
            f"GBDT PR-AUC={eval_report['arms']['gbdt']['pr_auc']:.4f} "
            f"(R@20={eval_report['arms']['gbdt']['recall_20pct_loc']:.4f}) "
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

    verdict = compute_binary_verdict(repo_reports, pooled_bootstrap)

    summary = {
        "schema_version": 2,
        "corpus": str(args.corpus),
        "commit_cap": min(args.commit_cap, COMMIT_CAP),
        "bootstrap_resamples": args.resamples,
        "bootstrap_seed": args.seed,
        "config": {
            "objective": args.objective,
            "max_depth": args.max_depth,
            "prior_trees": args.prior_trees,
            "residual_trees": args.residual_trees,
            "learning_rate": args.learning_rate,
            "min_leaf": args.min_leaf,
            "reg_lambda": args.reg_lambda,
            "min_gain": args.min_gain,
            "cross_repo_prior": not args.no_cross_repo_prior,
            "fold_snapshots": not args.no_fold_snapshots,
            "devmap_bin": str(devmap_bin) if devmap_bin else None,
        },
        "repositories": repo_reports,
        "pooled": {
            "total_test_instances": len(all_y),
            "total_test_positives": sum(all_y),
            "arms": pooled_arms,
            "paired_bootstrap": pooled_bootstrap,
        },
        "verdict": verdict,
    }

    summary_path = args.out / "summary.json"
    summary_path.write_text(json.dumps(summary, indent=2) + "\n", encoding="utf-8")
    print(f"VERDICT: {verdict['decision'].upper()} (failed_gates={verdict['failed_gates']})")
    print(f"Wrote benchmark summary to {summary_path}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
