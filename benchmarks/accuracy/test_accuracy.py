#!/usr/bin/env python3
"""Unit tests for the multi-repo blast-radius and regression-suspects accuracy harness."""
from __future__ import annotations

import json
from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
import run_accuracy as ra


class AccuracyMetricsTest(unittest.TestCase):
    def test_prf_exact_match(self) -> None:
        m = ra.compute_prf({"a.rs", "b.rs"}, {"a.rs", "b.rs"})
        self.assertEqual(m["tp"], 2)
        self.assertEqual(m["fp"], 0)
        self.assertEqual(m["fn"], 0)
        self.assertAlmostEqual(m["precision"], 1.0)
        self.assertAlmostEqual(m["recall"], 1.0)
        self.assertAlmostEqual(m["f1"], 1.0)

    def test_prf_partial_overlap(self) -> None:
        m = ra.compute_prf({"a.rs", "c.rs"}, {"a.rs", "b.rs"})
        self.assertEqual(m["tp"], 1)
        self.assertEqual(m["fp"], 1)
        self.assertEqual(m["fn"], 1)
        self.assertAlmostEqual(m["precision"], 0.5)
        self.assertAlmostEqual(m["recall"], 0.5)
        self.assertAlmostEqual(m["f1"], 0.5)

    def test_rank_metrics_hit1_hit5_mrr(self) -> None:
        m1 = ra.compute_rank_metrics(["aaa", "bbb", "ccc"], "aaa")
        self.assertEqual(m1["hit_at_1"], 1)
        self.assertEqual(m1["hit_at_5"], 1)
        self.assertAlmostEqual(m1["rr"], 1.0)

        m3 = ra.compute_rank_metrics(["aaa", "bbb", "ccc"], "ccc")
        self.assertEqual(m3["hit_at_1"], 0)
        self.assertEqual(m3["hit_at_5"], 1)
        self.assertAlmostEqual(m3["rr"], 1.0 / 3.0)

        m_miss = ra.compute_rank_metrics(["aaa", "bbb"], "zzz")
        self.assertEqual(m_miss["hit_at_1"], 0)
        self.assertEqual(m_miss["hit_at_5"], 0)
        self.assertAlmostEqual(m_miss["rr"], 0.0)

    def test_refutation_verdicts_blast_and_suspects(self) -> None:
        # Both pass
        v_pass = ra.evaluate_verdicts(
            {
                "devmap_impact": {"micro_recall": 0.85, "walk_incomplete_rate": 0.10},
                "devmap_blast": {"complete_false_rate": 0.20},
            },
            {
                "devmap_suspects": {"hit_at_5": 0.70},
                "git_blame_recency": {"hit_at_5": 0.50},
            },
        )
        self.assertEqual(v_pass["blast_radius"]["verdict"], "PASSED")
        self.assertEqual(v_pass["regression_suspects"]["verdict"], "PASSED")

        # Blast refuted by recall < 80% and complete_false > 50%; suspects refuted by tie/loss
        v_ref = ra.evaluate_verdicts(
            {
                "devmap_impact": {"micro_recall": 0.65, "walk_incomplete_rate": 0.10},
                "devmap_blast": {"complete_false_rate": 0.60},
            },
            {
                "devmap_suspects": {"hit_at_5": 0.50},
                "git_blame_recency": {"hit_at_5": 0.50},
            },
        )
        self.assertEqual(v_ref["blast_radius"]["verdict"], "REFUTED")
        self.assertEqual(len(v_ref["blast_radius"]["reasons"]), 2)
        self.assertEqual(v_ref["regression_suspects"]["verdict"], "REFUTED")

    def test_corpus_excludes_owner_repos(self) -> None:
        corpus = json.loads((Path(__file__).resolve().parent / "corpus.json").read_text())
        self.assertGreaterEqual(len(corpus["repositories"]), 3)
        for repo in corpus["repositories"]:
            slug = repo["repo"].lower()
            for forbidden in ra.EXCLUDED_OWNER_REPOS:
                self.assertNotIn(forbidden, slug)


if __name__ == "__main__":
    unittest.main()
