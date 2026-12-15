"""Unit tests for benchmarks/semantic_conflict_replay.py."""

import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import semantic_conflict_replay as scr


class SemanticConflictReplayTests(unittest.TestCase):
    def test_auroc_and_pr_auc_perfect_ranking(self) -> None:
        y_true = [True, True, False, False]
        scores = [8000, 6500, 4333, 0]
        self.assertEqual(scr.compute_auroc(y_true, scores), 1.0)
        self.assertEqual(scr.compute_pr_auc(y_true, scores), 1.0)

    def test_auroc_handles_ties_deterministically(self) -> None:
        y_true = [True, False]
        scores = [5000, 5000]
        self.assertEqual(scr.compute_auroc(y_true, scores), 0.5)

    def test_summarize_replay_computes_tiers_hops_and_latency(self) -> None:
        sample = {
            "repo": "/tmp/repo",
            "commits_evaluated": 4,
            "records": [
                {
                    "merge_sha": "aaa",
                    "textual_conflict": True,
                    "semantic_resolution": False,
                    "merge_break": True,
                    "baseline_has_conflicts": True,
                    "scored_has_conflicts": True,
                    "scored_max_score": 7050,
                    "scored_max_tier": "critical",
                    "scored_min_distance": 0,
                    "scored_budget_exhausted": False,
                    "baseline_latency_us": 100,
                    "scored_latency_us": 150,
                },
                {
                    "merge_sha": "bbb",
                    "textual_conflict": False,
                    "semantic_resolution": True,
                    "merge_break": True,
                    "baseline_has_conflicts": False,
                    "scored_has_conflicts": True,
                    "scored_max_score": 6383,
                    "scored_max_tier": "high",
                    "scored_min_distance": 2,
                    "scored_budget_exhausted": False,
                    "baseline_latency_us": 100,
                    "scored_latency_us": 160,
                },
                {
                    "merge_sha": "ccc",
                    "textual_conflict": False,
                    "semantic_resolution": False,
                    "merge_break": False,
                    "baseline_has_conflicts": True,
                    "scored_has_conflicts": True,
                    "scored_max_score": 1000,
                    "scored_max_tier": "low",
                    "scored_min_distance": 0,
                    "scored_budget_exhausted": False,
                    "baseline_latency_us": 100,
                    "scored_latency_us": 140,
                },
                {
                    "merge_sha": "ddd",
                    "textual_conflict": False,
                    "semantic_resolution": False,
                    "merge_break": False,
                    "baseline_has_conflicts": False,
                    "scored_has_conflicts": False,
                    "scored_max_score": 0,
                    "scored_max_tier": None,
                    "scored_min_distance": None,
                    "scored_budget_exhausted": False,
                    "baseline_latency_us": 100,
                    "scored_latency_us": 130,
                },
            ],
        }
        summary = scr.summarize_replay(sample)
        self.assertEqual(summary["commits_evaluated"], 4)
        self.assertEqual(summary["ground_truth_breaks"], 2)
        self.assertEqual(summary["tier_break_rates"]["critical"]["break_rate"], 1.0)
        self.assertEqual(summary["tier_break_rates"]["high"]["break_rate"], 1.0)
        self.assertEqual(summary["tier_break_rates"]["low"]["break_rate"], 0.0)
        self.assertEqual(summary["ranking"]["auroc"], 1.0)
        self.assertEqual(summary["ranking"]["pr_auc"], 1.0)
        self.assertEqual(summary["tiered_operating_points"][">=high"]["f1"], 1.0)
        self.assertLess(summary["baseline_1hop"]["f1"], 1.0)
        md = scr.format_markdown(summary)
        self.assertIn("Tier-Level Break Rates", md)
        self.assertIn("Baseline (1-hop binary)", md)


if __name__ == "__main__":
    unittest.main()
