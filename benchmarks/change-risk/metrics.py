#!/usr/bin/env python3
"""Ranking metrics and paired bootstrap confidence intervals for change-risk scoring."""
from __future__ import annotations

import random
from typing import Callable


def pr_auc(y_true: list[int], y_score: list[float]) -> float:
    """Compute exact Average Precision (PR-AUC) with deterministic tie-breaking.

    Ties in predicted score are broken by original index to remain deterministic.
    Returns 0.0 if there are no positive examples.
    """
    n = len(y_true)
    if n == 0:
        return 0.0
    total_pos = sum(y_true)
    if total_pos == 0:
        return 0.0

    order = sorted(range(n), key=lambda i: (-y_score[i], i))
    tp = 0
    ap = 0.0
    for rank, idx in enumerate(order, start=1):
        if y_true[idx] == 1:
            tp += 1
            ap += tp / rank
    return ap / total_pos


def recall_at_20pct_loc(y_true: list[int], y_score: list[float], loc: list[float]) -> float:
    """Compute Recall@20% LOC effort.

    Ranks commits by descending predicted risk (ties broken by smaller LOC first,
    then index), inspects commits until cumulative LOC reaches 20% of total LOC
    (always inspecting at least the top commit if its LOC exceeds 20% only when
    strictly within budget, or partial credit? Standard effort-aware definition:
    include commit while `cum_loc + commit_loc <= budget` or include the straddling
    commit proportionally? We use the standard discrete effort-aware cutoff:
    accumulate commits whose cumulative LOC <= 20% of total LOC, with minimum
    1 commit when budget > 0 and first commit <= budget; if all commits exceed
    budget, return 0.0).
    """
    n = len(y_true)
    if n == 0:
        return 0.0
    total_pos = sum(y_true)
    if total_pos == 0:
        return 0.0
    total_loc = sum(max(1.0, float(v)) for v in loc)
    budget = 0.20 * total_loc

    order = sorted(range(n), key=lambda i: (-y_score[i], max(1.0, float(loc[i])), i))
    cum_loc = 0.0
    caught = 0
    for idx in order:
        c_loc = max(1.0, float(loc[idx]))
        if cum_loc + c_loc <= budget:
            cum_loc += c_loc
            if y_true[idx] == 1:
                caught += 1
        elif cum_loc < budget:
            # Stop once budget would be exceeded (strict 20% LOC effort ceiling).
            break
    return caught / total_pos


def paired_bootstrap_ci(
    y_true: list[int],
    score_a: list[float],
    score_b: list[float],
    loc: list[float],
    metric_fn: Callable[[list[int], list[float], list[float]], float],
    n_resamples: int = 2_000,
    seed: int = 20261217,
) -> dict[str, float]:
    """Paired bootstrap 95% CI for `metric(A) - metric(B)` over `n_resamples`.

    Uses a fixed PRNG seed for strict reproducibility.
    """
    n = len(y_true)
    if n == 0:
        return {
            "metric_a": 0.0,
            "metric_b": 0.0,
            "diff": 0.0,
            "ci_low": 0.0,
            "ci_high": 0.0,
            "clears_zero": False,
        }

    point_a = metric_fn(y_true, score_a, loc)
    point_b = metric_fn(y_true, score_b, loc)
    point_diff = point_a - point_b

    rng = random.Random(seed)
    diffs: list[float] = []
    for _ in range(n_resamples):
        idxs = [rng.randrange(n) for _ in range(n)]
        yb = [y_true[i] for i in idxs]
        if sum(yb) == 0:
            diffs.append(0.0)
            continue
        sa = [score_a[i] for i in idxs]
        sb = [score_b[i] for i in idxs]
        lb = [loc[i] for i in idxs]
        diffs.append(metric_fn(yb, sa, lb) - metric_fn(yb, sb, lb))

    diffs.sort()
    lo_idx = int(0.025 * len(diffs))
    hi_idx = min(len(diffs) - 1, int(0.975 * len(diffs)))
    ci_low = diffs[lo_idx]
    ci_high = diffs[hi_idx]
    return {
        "metric_a": round(point_a, 4),
        "metric_b": round(point_b, 4),
        "diff": round(point_diff, 4),
        "ci_low": round(ci_low, 4),
        "ci_high": round(ci_high, 4),
        "clears_zero": ci_low > 0.0,
    }


def metric_pr_auc(y_true: list[int], y_score: list[float], _loc: list[float]) -> float:
    return pr_auc(y_true, y_score)


def metric_recall_20pct_loc(y_true: list[int], y_score: list[float], loc: list[float]) -> float:
    return recall_at_20pct_loc(y_true, y_score, loc)
