#!/usr/bin/env python3
"""Unit tests for the change-risk benchmark harness.

Verifies:
- Owner-repository exclusions
- Strict temporal leakage prevention (future fixes masked from training labels)
- PR-AUC and Recall@20% LOC effort accuracy
- Paired bootstrap 95% confidence interval determinism and significance detection
- Shallow GBDT sidecar JSON schema compliance (`depth <= 3`, `trees <= 64`, cold-start guard)
"""
from __future__ import annotations

import json
import math
from pathlib import Path
import sqlite3
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
from extract_dataset import (
    CANONICAL_FEATURES,
    apply_graph_snapshot_to_rows,
    extract_graph_metrics_from_devmap_db,
    label_for_split,
    parse_deleted_preimage_hunks,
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
    CHANGE_RISK_SCHEMA_VERSION,
    MAX_TREE_COUNT,
    MAX_TREE_DEPTH,
    ShallowGBDT,
    compute_effort_normalized_targets,
)
from run_benchmark import build_temporal_splits, compute_binary_verdict


class TestChangeRiskHarness(unittest.TestCase):
    def test_owner_repo_exclusions_enforced(self) -> None:
        for forbidden in ("DevCouncil", "GitPulse", "Manvi", "Portfolio-VBCR"):
            with self.assertRaises(ValueError):
                validate_non_owner_repo(forbidden, f"bharathvbcr/{forbidden}")
        # External corpus repos are accepted.
        validate_non_owner_repo("ripgrep", "BurntSushi/ripgrep")
        validate_non_owner_repo("zap", "uber-go/zap")
        validate_non_owner_repo("zod", "colinhacks/zod")

    def test_temporal_leakage_prevention_masks_future_fixes(self) -> None:
        split_ts = 1_700_000_000
        # Commit fixed BEFORE the split is visible in training.
        past_fixed = {"sha": "aaa", "timestamp": 1_690_000_000, "first_fix_timestamp": 1_695_000_000}
        # Commit fixed AFTER the split MUST be masked to 0 during training!
        future_fixed = {"sha": "bbb", "timestamp": 1_699_000_000, "first_fix_timestamp": 1_705_000_000}
        # Clean commit stays 0 in both train and test.
        clean = {"sha": "ccc", "timestamp": 1_699_500_000, "first_fix_timestamp": None}

        self.assertEqual(label_for_split(past_fixed, split_ts, is_train=True), 1)
        self.assertEqual(label_for_split(future_fixed, split_ts, is_train=True), 0)
        self.assertEqual(label_for_split(future_fixed, split_ts, is_train=False), 1)
        self.assertEqual(label_for_split(clean, split_ts, is_train=True), 0)
        self.assertEqual(label_for_split(clean, split_ts, is_train=False), 0)

    def test_temporal_splits_are_strictly_chronological(self) -> None:
        commits = [{"sha": f"c{i}", "timestamp": 1_000 + i * 10} for i in range(100)]
        splits = build_temporal_splits(commits)
        self.assertGreaterEqual(len(splits), 4)
        for train_rows, test_rows, split_ts in splits:
            self.assertLess(max(r["timestamp"] for r in train_rows), min(r["timestamp"] for r in test_rows))
            self.assertEqual(split_ts, test_rows[0]["timestamp"])

    def test_merge_combined_diff_refused(self) -> None:
        combined = "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n@@@ -10,2 -12,2 +10,3 @@@\n"
        self.assertEqual(parse_deleted_preimage_hunks(combined, (".rs",)), [])

    def test_pr_auc_and_recall_at_20pct_loc(self) -> None:
        # Perfect ranking: all positives ranked above all negatives.
        y = [1, 1, 0, 0, 0, 0, 0, 0, 0, 0]
        perfect = [0.95, 0.90, 0.4, 0.3, 0.2, 0.1, 0.05, 0.04, 0.03, 0.01]
        loc = [10.0] * 10  # total LOC = 100, 20% budget = 20 -> catches top 2 commits
        self.assertAlmostEqual(pr_auc(y, perfect), 1.0, places=6)
        self.assertAlmostEqual(recall_at_20pct_loc(y, perfect, loc), 1.0, places=6)

        # Inverted ranking: positives ranked last -> Recall@20% LOC = 0.0.
        inverted = list(reversed(perfect))
        self.assertEqual(recall_at_20pct_loc(y, inverted, loc), 0.0)
        self.assertLess(pr_auc(y, inverted), 0.25)

    def test_paired_bootstrap_ci_determinism_and_separation(self) -> None:
        y = [1 if i % 4 == 0 else 0 for i in range(80)]
        good = [0.9 if yi == 1 else 0.1 for yi in y]
        bad = [0.5 for _ in y]
        loc = [10.0] * 80

        res1 = paired_bootstrap_ci(y, good, bad, loc, metric_pr_auc, n_resamples=500, seed=42)
        res2 = paired_bootstrap_ci(y, good, bad, loc, metric_pr_auc, n_resamples=500, seed=42)
        self.assertEqual(res1, res2, "bootstrap CI must be deterministic for fixed seed")
        self.assertTrue(res1["clears_zero"])
        self.assertGreater(res1["ci_low"], 0.0)

        # Identical models have zero diff and do not clear zero.
        same = paired_bootstrap_ci(y, good, good, loc, metric_recall_20pct_loc, n_resamples=500, seed=42)
        self.assertEqual(same["diff"], 0.0)
        self.assertFalse(same["clears_zero"])

    def test_gbdt_sidecar_export_bounds_and_cold_start(self) -> None:
        # Sparse training set triggers cold-start guard.
        X_small = [[float(i)] * len(CANONICAL_FEATURES) for i in range(20)]
        y_small = [1 if i < 5 else 0 for i in range(20)]
        cold = ShallowGBDT(min_labeled_fixes=30).fit(X_small, y_small)
        self.assertTrue(cold.is_cold_start())
        self.assertEqual(len(cold.trees), 0)

        # Sufficiently labeled synthetic dataset fits bounded trees <= depth 3, <= 64 trees.
        X = [[float(i % 10), float((i * 3) % 7)] + [0.0] * (len(CANONICAL_FEATURES) - 2) for i in range(160)]
        y = [1 if (row[0] >= 6 and row[1] >= 3) else 0 for row in X]
        model = ShallowGBDT(n_trees=16, max_depth=3, min_labeled_fixes=20).fit(X, y)
        self.assertFalse(model.is_cold_start())
        self.assertLessEqual(len(model.trees), MAX_TREE_COUNT)

        sidecar = model.to_sidecar_dict("unit-test", "example/repo", "abc123")
        self.assertEqual(sidecar["schema_version"], CHANGE_RISK_SCHEMA_VERSION)
        # Verify JSON round-trip and depth <= MAX_TREE_DEPTH.
        encoded = json.dumps(sidecar)
        decoded = json.loads(encoded)
        for tree in decoded["trees"]:
            nodes = tree["nodes"]

            def max_depth(idx: int) -> int:
                node = nodes[idx]
                if node["kind"] == "leaf":
                    return 0
                return 1 + max(max_depth(node["left"]), max_depth(node["right"]))

            self.assertLessEqual(max_depth(0), MAX_TREE_DEPTH)

    def test_effort_normalized_objective_and_stump_depth(self) -> None:
        targets = compute_effort_normalized_targets([1, 1, 0], [10.0, 1000.0, 5.0])
        self.assertAlmostEqual(targets[0], 1.0 / math.log1p(10.0), places=6)
        self.assertAlmostEqual(targets[1], 1.0 / math.log1p(1000.0), places=6)
        self.assertEqual(targets[2], 0.0)
        self.assertGreater(targets[0], targets[1], "smaller defective commits have higher defect density")

        # Fit depth-1 regularized stumps on effort-normalized target.
        X: list[list[float]] = []
        y: list[int] = []
        locs: list[float] = []
        for i in range(160):
            risk_signal = 10.0 if i % 4 == 0 else 1.0
            loc = 15.0 if i % 4 == 0 else 200.0
            row = [risk_signal] + [0.0] * (len(CANONICAL_FEATURES) - 2) + [loc]
            X.append(row)
            y.append(1 if i % 4 == 0 else 0)
            locs.append(loc)

        stumps = ShallowGBDT(
            n_trees=12,
            max_depth=1,
            learning_rate=0.05,
            min_leaf=10,
            reg_lambda=10.0,
            min_gain=1e-4,
            min_labeled_fixes=20,
            objective="effort_normalized",
        ).fit(X, y, diff_loc=locs)
        self.assertFalse(stumps.is_cold_start())
        self.assertGreater(len(stumps.trees), 0)
        for tree in stumps.trees:
            nodes = tree["nodes"]

            def depth(idx: int) -> int:
                node = nodes[idx]
                if node["kind"] == "leaf":
                    return 0
                return 1 + max(depth(node["left"]), depth(node["right"]))

            self.assertLessEqual(depth(0), 1)

        preds = stumps.predict_proba(X)
        self.assertGreater(pr_auc(y, preds), 0.9)

    def test_cross_repo_prior_shrink_to_prior_and_cold_start_rescue(self) -> None:
        X_prior = [[10.0 if i % 3 == 0 else 1.0] + [0.0] * (len(CANONICAL_FEATURES) - 2) + [20.0] for i in range(150)]
        y_prior = [1 if i % 3 == 0 else 0 for i in range(150)]
        prior = ShallowGBDT(
            n_trees=10,
            max_depth=2,
            learning_rate=0.05,
            min_leaf=10,
            reg_lambda=15.0,
            min_gain=1e-4,
            min_labeled_fixes=20,
            objective="effort_normalized",
        ).fit(X_prior, y_prior)
        self.assertFalse(prior.is_cold_start())

        # Target repo has only 5 labeled fixes (< 30 cold-start threshold),
        # but cross-repo prior rescues it without fitting noisy target trees.
        X_cold = [[10.0 if i < 5 else 1.0] + [0.0] * (len(CANONICAL_FEATURES) - 2) + [20.0] for i in range(30)]
        y_cold = [1 if i < 5 else 0 for i in range(30)]
        adapted = ShallowGBDT(
            n_trees=6,
            max_depth=2,
            learning_rate=0.05,
            min_leaf=10,
            reg_lambda=15.0,
            min_gain=1e-4,
            min_labeled_fixes=30,
            objective="effort_normalized",
        ).fit(X_cold, y_cold, prior_model=prior)
        self.assertTrue(adapted.used_cross_repo_prior)
        self.assertFalse(adapted.is_cold_start())
        self.assertEqual(len(adapted.trees), len(prior.trees))
        self.assertLessEqual(len(adapted.trees), MAX_TREE_COUNT)

    def test_fold_aligned_devmap_db_snapshot_extraction_and_application(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_str:
            db_path = Path(tmp_str) / "devmap.sqlite"
            con = sqlite3.connect(str(db_path))
            try:
                con.executescript(
                    """
                    CREATE TABLE generations (id INTEGER PRIMARY KEY);
                    CREATE TABLE paths (id INTEGER PRIMARY KEY, path TEXT NOT NULL);
                    CREATE TABLE generation_nodes (
                        generation_id INTEGER NOT NULL,
                        file_id INTEGER NOT NULL,
                        kind TEXT NOT NULL,
                        body_nodes INTEGER
                    );
                    CREATE TABLE edge_rows (
                        source_file_id INTEGER NOT NULL,
                        target_file_id INTEGER NOT NULL,
                        edge_kind TEXT NOT NULL,
                        valid_from INTEGER NOT NULL,
                        valid_to INTEGER
                    );
                    INSERT INTO generations (id) VALUES (1);
                    INSERT INTO paths (id, path) VALUES (1, 'src/core.rs'), (2, 'src/mid.rs'), (3, 'src/app.rs');
                    INSERT INTO generation_nodes VALUES
                        (1, 1, 'File', 0),
                        (1, 1, 'Function', 40),
                        (1, 1, 'Struct', 10),
                        (1, 2, 'Function', 25),
                        (1, 3, 'Function', 15);
                    INSERT INTO edge_rows VALUES
                        (2, 1, 'Calls', 1, NULL),
                        (3, 2, 'Calls', 1, NULL),
                        (1, 1, 'Contains', 1, NULL);
                    """
                )
                con.commit()
            finally:
                con.close()

            metrics = extract_graph_metrics_from_devmap_db(db_path, (".rs",))
            self.assertEqual(metrics["src/core.rs"]["symbol_count"], 2.0)
            self.assertEqual(metrics["src/core.rs"]["total_body_nodes"], 50.0)
            self.assertEqual(metrics["src/core.rs"]["call_fan_in"], 1.0)
            self.assertEqual(metrics["src/core.rs"]["blast_radius"], 2.0)

            rows = [
                {
                    "sha": "c1",
                    "timestamp": 1000,
                    "files": ["src/core.rs"],
                    "first_fix_timestamp": 2000,
                    "features": {k: 0.0 for k in CANONICAL_FEATURES},
                }
            ]
            updated = apply_graph_snapshot_to_rows(rows, metrics)
            self.assertEqual(updated[0]["features"]["blast_radius"], 2.0)
            self.assertEqual(updated[0]["features"]["call_fan_in"], 1.0)
            self.assertEqual(updated[0]["features"]["touched_symbols"], 2.0)
            self.assertEqual(updated[0]["features"]["total_body_nodes"], 50.0)
            # Original rows are not mutated, and temporal label masking still holds.
            self.assertEqual(rows[0]["features"]["blast_radius"], 0.0)
            self.assertEqual(label_for_split(updated[0], split_timestamp=1500, is_train=True), 0)
            self.assertEqual(label_for_split(updated[0], split_timestamp=1500, is_train=False), 1)

    def test_binary_verdict_enforces_all_gates(self) -> None:
        passing_boot = {
            "gbdt_vs_diff_size": {"pr_auc": {"clears_zero": True}, "recall_20pct_loc": {"clears_zero": True}},
            "gbdt_vs_merge_queue_heuristic": {"pr_auc": {"clears_zero": True}, "recall_20pct_loc": {"clears_zero": True}},
            "gbdt_vs_linear_ablation": {"pr_auc": {"clears_zero": True}, "recall_20pct_loc": {"clears_zero": True}},
        }
        low_gap = [{"repo_name": "ripgrep", "overfitting_diagnostics": {"train_minus_test_gap": 0.02}}]
        self.assertEqual(compute_binary_verdict(low_gap, passing_boot)["decision"], "adopt")

        high_gap = [{"repo_name": "ripgrep", "overfitting_diagnostics": {"train_minus_test_gap": 0.06}}]
        self.assertEqual(compute_binary_verdict(high_gap, passing_boot)["decision"], "drop")


if __name__ == "__main__":
    unittest.main()
