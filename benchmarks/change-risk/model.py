#!/usr/bin/env python3
"""Pure-Python shallow GBDT, linear ablation, and heuristic risk baselines.

Exports fitted GBDT ensembles directly to the compact `change-risk-model.v1.json`
sidecar schema consumed by `rust/devmap-query/src/change_risk.rs`.
"""
from __future__ import annotations

import math
from typing import Any

CHANGE_RISK_SCHEMA_VERSION = 1
MAX_TREE_DEPTH = 3
MAX_TREE_COUNT = 64
DEFAULT_MIN_LABELED_FIXES = 30

CANONICAL_FEATURES = [
    "blast_radius",
    "call_fan_in",
    "touched_symbols",
    "hot_file_overlap",
    "total_body_nodes",
    "file_churn",
    "prior_fix_density",
    "prior_revert_density",
    "diff_dispersion",
    "diff_loc",
]


def sigmoid(x: float) -> float:
    x = max(-50.0, min(50.0, x))
    return 1.0 / (1.0 + math.exp(-x))


def compute_effort_normalized_targets(y: list[int], diff_loc: list[float]) -> list[float]:
    """Compute effort-normalized defect density targets: `label / log1p(diff_loc)`."""
    if len(y) != len(diff_loc):
        raise ValueError(f"y ({len(y)}) and diff_loc ({len(diff_loc)}) must have equal length")
    return [float(yi) / math.log1p(max(1.0, float(loc))) for yi, loc in zip(y, diff_loc)]


def _scale_tree_leaves(nodes: list[dict[str, Any]], factor: float) -> list[dict[str, Any]]:
    scaled: list[dict[str, Any]] = []
    for node in nodes:
        if node["kind"] == "leaf":
            scaled.append({"kind": "leaf", "value": round(float(node["value"]) * factor, 6)})
        else:
            scaled.append(dict(node))
    return scaled


def extract_matrix(rows: list[dict[str, Any]], feature_names: list[str] = CANONICAL_FEATURES) -> list[list[float]]:
    return [[float(r["features"].get(name, 0.0)) for name in feature_names] for r in rows]


# ---------------------------------------------------------------------------
# Baseline 1: Diff-size baseline (`diff_loc`)
# ---------------------------------------------------------------------------
def score_diff_size(rows: list[dict[str, Any]]) -> list[float]:
    return [float(r["features"].get("diff_loc", 0.0)) for r in rows]


# ---------------------------------------------------------------------------
# Baseline 2: Hardcoded `rust/devmap-query/src/merge_queue.rs:L647-L659`
#   risk_score = blast_radius * 10 + conflict_degree * 25 + touched_symbols * 3 + hot_overlap * 15
# (Single historical commit has conflict_degree = 0.)
# ---------------------------------------------------------------------------
def score_merge_queue_heuristic(rows: list[dict[str, Any]]) -> list[float]:
    scores: list[float] = []
    for r in rows:
        f = r["features"]
        s = (
            float(f.get("blast_radius", 0.0)) * 10.0
            + float(f.get("touched_symbols", 0.0)) * 3.0
            + float(f.get("hot_file_overlap", 0.0)) * 15.0
        )
        scores.append(s)
    return scores


# ---------------------------------------------------------------------------
# Baseline 3: Hardcoded `rust/devmap-analyze/src/graph_intel.rs:L547-L570`
#   score = commits * (1 + ln_1p(inbound_fan_in)) * (1 + ln_1p(total_body_nodes / 500))
# ---------------------------------------------------------------------------
def score_graph_intel_hotspot(rows: list[dict[str, Any]]) -> list[float]:
    scores: list[float] = []
    for r in rows:
        f = r["features"]
        churn = max(0.0, float(f.get("file_churn", 0.0)))
        fan_in = max(0.0, float(f.get("call_fan_in", 0.0)))
        body_nodes = max(0.0, float(f.get("total_body_nodes", 0.0)))
        size_weight = 1.0 + math.log1p(body_nodes / 500.0) if body_nodes > 0.0 else 1.0
        s = churn * (1.0 + math.log1p(fan_in)) * size_weight
        scores.append(s)
    return scores


# ---------------------------------------------------------------------------
# Baseline 4: Linear ablation (L2-regularized logistic regression)
# ---------------------------------------------------------------------------
class LinearLogisticAblation:
    def __init__(self, lr: float = 0.1, l2: float = 1.0, epochs: int = 120) -> None:
        self.lr = lr
        self.l2 = l2
        self.epochs = epochs
        self.means: list[float] = []
        self.stds: list[float] = []
        self.weights: list[float] = []
        self.bias: float = 0.0

    def fit(self, X: list[list[float]], y: list[int]) -> "LinearLogisticAblation":
        n = len(X)
        d = len(X[0]) if n > 0 else 0
        if n == 0 or d == 0:
            return self
        self.means = [sum(row[j] for row in X) / n for j in range(d)]
        self.stds = []
        for j in range(d):
            var = sum((row[j] - self.means[j]) ** 2 for row in X) / n
            self.stds.append(math.sqrt(var) if var > 1e-12 else 1.0)

        Xs = [[(row[j] - self.means[j]) / self.stds[j] for j in range(d)] for row in X]
        pos = sum(y)
        p0 = max(1e-4, min(1.0 - 1e-4, pos / n))
        self.bias = math.log(p0 / (1.0 - p0))
        self.weights = [0.0] * d

        for _ in range(self.epochs):
            grad_w = [0.0] * d
            grad_b = 0.0
            for i in range(n):
                z = self.bias + sum(self.weights[j] * Xs[i][j] for j in range(d))
                err = sigmoid(z) - y[i]
                grad_b += err
                for j in range(d):
                    grad_w[j] += err * Xs[i][j]
            self.bias -= self.lr * (grad_b / n)
            for j in range(d):
                self.weights[j] -= self.lr * (grad_w[j] / n + self.l2 * self.weights[j] / n)
        return self

    def predict_proba(self, X: list[list[float]]) -> list[float]:
        d = len(self.weights)
        if d == 0:
            return [0.5] * len(X)
        out: list[float] = []
        for row in X:
            z = self.bias + sum(
                self.weights[j] * ((row[j] - self.means[j]) / self.stds[j]) for j in range(d)
            )
            out.append(sigmoid(z))
        return out


# ---------------------------------------------------------------------------
# Experimental model: Shallow GBDT (depth <= 3, capped trees <= 64)
# Exports directly to `change-risk-model.v1.json` for pure-Rust evaluation.
# ---------------------------------------------------------------------------
def _fit_regression_tree(
    X: list[list[float]],
    grads: list[float],
    hess: list[float],
    indices: list[int],
    max_depth: int,
    min_leaf: int,
    reg_lambda: float,
    min_gain: float,
) -> list[dict[str, Any]]:
    """Build one shallow Newton-step regression tree in flat-array JSON format."""
    nodes: list[dict[str, Any]] = []

    def leaf_value(idxs: list[int]) -> float:
        g_sum = sum(grads[i] for i in idxs)
        h_sum = sum(hess[i] for i in idxs)
        return -g_sum / (h_sum + reg_lambda)

    def build(idxs: list[int], depth: int) -> int:
        node_idx = len(nodes)
        nodes.append({"kind": "leaf", "value": 0.0})  # placeholder

        if depth >= max_depth or len(idxs) < 2 * min_leaf:
            nodes[node_idx] = {"kind": "leaf", "value": round(leaf_value(idxs), 6)}
            return node_idx

        total_g = sum(grads[i] for i in idxs)
        total_h = sum(hess[i] for i in idxs)
        parent_score = (total_g * total_g) / (total_h + reg_lambda)

        best_gain = min_gain
        best_feat = -1
        best_thresh = 0.0
        n_features = len(X[0])

        for feat in range(n_features):
            pairs = sorted((X[i][feat], i) for i in idxs)
            # Candidate thresholds at quantile/distinct value changes.
            left_g = 0.0
            left_h = 0.0
            n_pairs = len(pairs)
            for pos in range(n_pairs - 1):
                val, idx = pairs[pos]
                left_g += grads[idx]
                left_h += hess[idx]
                next_val = pairs[pos + 1][0]
                if val == next_val:
                    continue
                left_cnt = pos + 1
                right_cnt = n_pairs - left_cnt
                if left_cnt < min_leaf or right_cnt < min_leaf:
                    continue
                right_g = total_g - left_g
                right_h = total_h - left_h
                gain = 0.5 * (
                    (left_g * left_g) / (left_h + reg_lambda)
                    + (right_g * right_g) / (right_h + reg_lambda)
                    - parent_score
                )
                if gain > best_gain:
                    best_gain = gain
                    best_feat = feat
                    best_thresh = 0.5 * (val + next_val)

        if best_feat < 0:
            nodes[node_idx] = {"kind": "leaf", "value": round(leaf_value(idxs), 6)}
            return node_idx

        left_idxs = [i for i in idxs if X[i][best_feat] <= best_thresh]
        right_idxs = [i for i in idxs if X[i][best_feat] > best_thresh]
        if len(left_idxs) < min_leaf or len(right_idxs) < min_leaf:
            nodes[node_idx] = {"kind": "leaf", "value": round(leaf_value(idxs), 6)}
            return node_idx

        left_child = build(left_idxs, depth + 1)
        right_child = build(right_idxs, depth + 1)
        nodes[node_idx] = {
            "kind": "split",
            "feature_index": best_feat,
            "threshold": round(best_thresh, 6),
            "left": left_child,
            "right": right_child,
        }
        return node_idx

    build(indices, 0)
    return nodes


class ShallowGBDT:
    def __init__(
        self,
        n_trees: int = 32,
        max_depth: int = 3,
        learning_rate: float = 0.08,
        min_leaf: int = 8,
        reg_lambda: float = 5.0,
        min_gain: float = 0.05,
        min_labeled_fixes: int = DEFAULT_MIN_LABELED_FIXES,
        objective: str = "binary_logloss",
    ) -> None:
        if objective not in ("binary_logloss", "effort_normalized"):
            raise ValueError(f"unsupported objective: {objective!r}")
        self.n_trees = min(n_trees, MAX_TREE_COUNT)
        self.max_depth = min(max_depth, MAX_TREE_DEPTH)
        self.learning_rate = learning_rate
        self.min_leaf = min_leaf
        self.reg_lambda = reg_lambda
        self.min_gain = min_gain
        self.min_labeled_fixes = min_labeled_fixes
        self.objective = objective
        self.feature_names: list[str] = list(CANONICAL_FEATURES)
        self.base_score: float = 0.0
        self.trees: list[dict[str, Any]] = []
        self.labeled_fix_commits: int = 0
        self.total_training_commits: int = 0
        self.used_cross_repo_prior: bool = False

    def is_cold_start(self) -> bool:
        if self.used_cross_repo_prior and len(self.trees) > 0:
            return False
        return self.labeled_fix_commits < self.min_labeled_fixes or len(self.trees) == 0

    def _resolve_diff_loc(self, X: list[list[float]], diff_loc: list[float] | None) -> list[float]:
        if diff_loc is not None:
            return [max(1.0, float(v)) for v in diff_loc]
        if "diff_loc" in self.feature_names:
            loc_idx = self.feature_names.index("diff_loc")
            return [max(1.0, float(row[loc_idx])) for row in X]
        return [1.0] * len(X)

    def fit(
        self,
        X: list[list[float]],
        y: list[int],
        feature_names: list[str] = CANONICAL_FEATURES,
        diff_loc: list[float] | None = None,
        prior_model: "ShallowGBDT | None" = None,
    ) -> "ShallowGBDT":
        self.feature_names = list(feature_names)
        n = len(X)
        self.total_training_commits = n
        pos = sum(y)
        self.labeled_fix_commits = int(pos)
        self.trees = []
        self.used_cross_repo_prior = False

        has_prior = (
            prior_model is not None
            and not prior_model.is_cold_start()
            and prior_model.feature_names == self.feature_names
        )

        if has_prior and prior_model is not None:
            self.used_cross_repo_prior = True
            self.base_score = prior_model.base_score
            scale = prior_model.learning_rate / self.learning_rate if self.learning_rate > 0 else 1.0
            for tree in prior_model.trees[:MAX_TREE_COUNT]:
                self.trees.append({"nodes": _scale_tree_leaves(tree["nodes"], scale)})
            if n == 0:
                return self
            margins = self.predict_margin(X)
            # Include prior labeled fixes in sidecar metadata so downstream cold-start
            # checks reflect the pooled cross-repo training support.
            self.labeled_fix_commits = int(pos) + int(prior_model.labeled_fix_commits)
            self.total_training_commits = n + int(prior_model.total_training_commits)
        else:
            if n == 0 or pos < self.min_labeled_fixes or pos == n:
                if self.objective == "effort_normalized":
                    loc_vals = self._resolve_diff_loc(X, diff_loc) if n > 0 else []
                    targets = compute_effort_normalized_targets(y, loc_vals) if n > 0 else [0.0]
                    self.base_score = round(sum(targets) / max(1, len(targets)), 6)
                else:
                    p0 = max(1e-4, min(1.0 - 1e-4, pos / max(1, n)))
                    self.base_score = round(math.log(p0 / (1.0 - p0)), 6)
                return self
            if self.objective == "effort_normalized":
                loc_vals = self._resolve_diff_loc(X, diff_loc)
                targets = compute_effort_normalized_targets(y, loc_vals)
                self.base_score = round(sum(targets) / n, 6)
            else:
                p0 = max(1e-4, min(1.0 - 1e-4, pos / n))
                self.base_score = round(math.log(p0 / (1.0 - p0)), 6)
            margins = [self.base_score] * n

        # If target-repo fold has too few positives and we already have a cross-repo prior,
        # keep the pure LORO prior without fitting noisy target-repo residual trees.
        if has_prior and pos < self.min_labeled_fixes:
            return self

        effort_targets: list[float] = []
        if self.objective == "effort_normalized":
            loc_vals = self._resolve_diff_loc(X, diff_loc)
            effort_targets = compute_effort_normalized_targets(y, loc_vals)

        all_indices = list(range(n))
        budget = max(0, min(self.n_trees, MAX_TREE_COUNT - len(self.trees)))
        for _ in range(budget):
            if self.objective == "effort_normalized":
                grads = [margins[i] - effort_targets[i] for i in range(n)]
                hess = [1.0] * n
            else:
                probs = [sigmoid(m) for m in margins]
                grads = [probs[i] - y[i] for i in range(n)]
                hess = [max(1e-6, probs[i] * (1.0 - probs[i])) for i in range(n)]
            nodes = _fit_regression_tree(
                X=X,
                grads=grads,
                hess=hess,
                indices=all_indices,
                max_depth=self.max_depth,
                min_leaf=self.min_leaf,
                reg_lambda=self.reg_lambda,
                min_gain=self.min_gain,
            )
            # Early stop if tree collapsed to a trivial constant leaf with ~0 step.
            if len(nodes) == 1 and abs(nodes[0]["value"]) < 1e-5:
                break
            self.trees.append({"nodes": nodes})
            for i in range(n):
                margins[i] += self.learning_rate * self._eval_tree(nodes, X[i])
        return self

    @staticmethod
    def _eval_tree(nodes: list[dict[str, Any]], row: list[float]) -> float:
        idx = 0
        for _ in range(MAX_TREE_DEPTH + 1):
            node = nodes[idx]
            if node["kind"] == "leaf":
                return float(node["value"])
            if row[node["feature_index"]] <= node["threshold"]:
                idx = node["left"]
            else:
                idx = node["right"]
        return 0.0

    def predict_margin(self, X: list[list[float]]) -> list[float]:
        out: list[float] = []
        for row in X:
            margin = self.base_score
            for tree in self.trees:
                margin += self.learning_rate * self._eval_tree(tree["nodes"], row)
            out.append(margin)
        return out

    def predict_proba(self, X: list[list[float]]) -> list[float]:
        return [sigmoid(m) for m in self.predict_margin(X)]

    def to_sidecar_dict(self, model_id: str, repo_id: str, trained_at_commit: str | None = None) -> dict[str, Any]:
        """Export to `change-risk-model.v1.json` compatible with Rust `ChangeRiskModel`."""
        return {
            "schema_version": CHANGE_RISK_SCHEMA_VERSION,
            "model_id": model_id,
            "repo_id": repo_id,
            "trained_at_commit": trained_at_commit,
            "feature_names": list(self.feature_names),
            "labeled_fix_commits": self.labeled_fix_commits,
            "total_training_commits": self.total_training_commits,
            "min_labeled_fixes": self.min_labeled_fixes,
            "base_score": self.base_score,
            "learning_rate": self.learning_rate,
            "trees": self.trees,
        }
