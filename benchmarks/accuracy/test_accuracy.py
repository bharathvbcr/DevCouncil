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

    def test_parse_lsp_build_report_distinguishes_ran_reused_and_did_not_run(self) -> None:
        ran = ra.parse_lsp_build_report({
            "returncode": 0,
            "timed_out": False,
            "stdout": json.dumps({
                "lsp": {
                    "edges_added": 7,
                    "sites_resolved": 5,
                    "sites_left_unresolved": 2,
                    "reused_files": 0,
                    "reused_edges": 0,
                    "reused_sites": 0,
                    "servers": [
                        {
                            "binary": "gopls",
                            "version": "v0.25.0",
                            "ran": True,
                            "did_not_run": None,
                            "files_considered": 3,
                            "files_finished": 3,
                            "edges_added": 7,
                        }
                    ],
                }
            }),
        })
        self.assertTrue(ran["lsp_ran"])
        self.assertFalse(ran["did_not_run"])
        self.assertEqual(ran["lsp_edges_added"], 7)
        self.assertEqual(ran["lsp_sites_resolved"], 5)

        scoped = ra.parse_lsp_build_report(
            {
                "returncode": 0,
                "timed_out": False,
                "stdout": json.dumps({
                    "lsp": {
                        "edges_added": 4,
                        "sites_resolved": 4,
                        "sites_left_unresolved": 1,
                        "reused_files": 0,
                        "reused_edges": 0,
                        "reused_sites": 0,
                        "servers": [
                            {"binary": "rust-analyzer", "ran": True, "did_not_run": None, "edges_added": 4},
                            {"binary": "ruby-lsp", "ran": False, "did_not_run": "missing_binary", "edges_added": 0},
                        ],
                    }
                }),
            },
            expected_server="rust-analyzer",
        )
        self.assertTrue(scoped["lsp_ran"])
        self.assertFalse(scoped["did_not_run"])
        self.assertEqual(scoped["did_not_run_reasons"], [])

        reused_only = ra.parse_lsp_build_report({
            "returncode": 0,
            "timed_out": False,
            "stdout": json.dumps({
                "lsp": {
                    "edges_added": 7,
                    "sites_resolved": 5,
                    "sites_left_unresolved": 2,
                    "reused_files": 3,
                    "reused_edges": 7,
                    "reused_sites": 5,
                    "servers": [],
                }
            }),
        })
        self.assertTrue(reused_only["lsp_ran"])
        self.assertFalse(reused_only["did_not_run"])
        self.assertEqual(reused_only["lsp_reused_files"], 3)

        dnr = ra.parse_lsp_build_report({
            "returncode": 0,
            "timed_out": False,
            "stdout": json.dumps({
                "lsp": {
                    "edges_added": 0,
                    "sites_resolved": 0,
                    "sites_left_unresolved": 10,
                    "reused_files": 0,
                    "reused_edges": 0,
                    "reused_sites": 0,
                    "servers": [
                        {
                            "binary": "rust-analyzer",
                            "version": None,
                            "ran": False,
                            "did_not_run": "timed_out",
                            "files_considered": 10,
                            "files_finished": 0,
                            "edges_added": 0,
                        }
                    ],
                }
            }),
        })
        self.assertFalse(dnr["lsp_ran"])
        self.assertTrue(dnr["did_not_run"])
        self.assertEqual(dnr["did_not_run_reasons"], ["rust-analyzer: timed_out"])

        timed_out = ra.parse_lsp_build_report({"returncode": -9, "timed_out": True, "stdout": ""})
        self.assertFalse(timed_out["lsp_ran"])
        self.assertTrue(timed_out["did_not_run"])
        self.assertEqual(timed_out["did_not_run_reasons"], ["subprocess_timeout"])

    def test_aggregate_blast_arm_handles_completed_and_did_not_run_lsp_records(self) -> None:
        # Mixed completed + did-not-run rows: did-not-run must NOT dilute edges_added_median as 0
        mixed_rows = [
            {
                "devmap_impact_lsp": {
                    "tp": 3, "fp": 1, "fn": 1,
                    "precision": 0.75, "recall": 0.75, "f1": 0.75,
                    "walk_incomplete": False, "unavailable": False, "truncated": False,
                    "wall_s": 0.12, "build_wall_s": 4.5, "build_peak_rss_mb": 320.0,
                    "lsp_ran": True, "did_not_run": False, "did_not_run_reasons": [],
                    "lsp_edges_added": 12, "lsp_sites_resolved": 10,
                    "lsp_reused_files": 0, "lsp_reused_edges": 0,
                }
            },
            {
                "devmap_impact_lsp": {
                    "tp": 1, "fp": 0, "fn": 3,
                    "precision": 1.0, "recall": 0.25, "f1": 0.4,
                    "walk_incomplete": True, "unavailable": False, "truncated": False,
                    "wall_s": 0.10, "build_wall_s": 90.2, "build_peak_rss_mb": 1024.0,
                    "lsp_ran": False, "did_not_run": True,
                    "did_not_run_reasons": ["rust-analyzer: timed_out"],
                    "lsp_edges_added": 0, "lsp_sites_resolved": 0,
                    "lsp_reused_files": 0, "lsp_reused_edges": 0,
                }
            },
        ]
        agg = ra.aggregate_blast_arm(mixed_rows, "devmap_impact_lsp")
        self.assertEqual(agg["cases"], 2)
        self.assertEqual(agg["lsp_ran_count"], 1)
        self.assertAlmostEqual(agg["lsp_ran_rate"], 0.5)
        self.assertEqual(agg["did_not_run_count"], 1)
        self.assertAlmostEqual(agg["did_not_run_rate"], 0.5)
        self.assertEqual(agg["did_not_run_reasons"], {"rust-analyzer: timed_out": 1})
        # Median edges added is 12.0 (only from the 1 ran case), NOT 6.0!
        self.assertEqual(agg["lsp_edges_added_total"], 12)
        self.assertAlmostEqual(agg["lsp_edges_added_median"], 12.0)
        self.assertAlmostEqual(agg["build_peak_rss_mb_max"], 1024.0)

        # All did-not-run rows: must not divide by zero or report 0 edges
        all_dnr_rows = [mixed_rows[1]]
        agg_dnr = ra.aggregate_blast_arm(all_dnr_rows, "devmap_impact_lsp")
        self.assertEqual(agg_dnr["lsp_ran_count"], 0)
        self.assertEqual(agg_dnr["did_not_run_count"], 1)
        self.assertIsNone(agg_dnr["lsp_edges_added_total"])
        self.assertIsNone(agg_dnr["lsp_edges_added_median"])
        self.assertIsNone(agg_dnr["lsp_reused_files_total"])

        # Empty rows: must not divide by zero
        self.assertEqual(ra.aggregate_blast_arm([], "devmap_impact_lsp"), {"cases": 0})

    def test_render_report_with_completed_and_did_not_run_lsp_arms(self) -> None:
        base_impact = {
            "cases": 2, "tp": 2, "fp": 2, "fn": 4,
            "micro_precision": 0.5, "micro_recall": 0.3333, "micro_f1": 0.4,
            "macro_precision": 0.5, "macro_recall": 0.3333, "macro_f1": 0.4,
            "walk_incomplete_count": 2, "walk_incomplete_rate": 1.0,
            "unavailable_count": 0, "unavailable_rate": 0.0, "truncated_count": 0,
            "median_wall_s": 0.1, "build_median_wall_s": 0.5, "build_max_wall_s": 0.6,
            "build_peak_rss_mb_median": 64.0, "build_peak_rss_mb_max": 70.0,
        }
        base_blast = {
            "cases": 2, "tp": 3, "fp": 3, "fn": 3,
            "micro_precision": 0.5, "micro_recall": 0.5, "micro_f1": 0.5,
            "macro_precision": 0.5, "macro_recall": 0.5, "macro_f1": 0.5,
            "complete_false_count": 2, "complete_false_rate": 1.0,
            "walk_incomplete_count": 2, "walk_incomplete_rate": 1.0,
            "seeds_capped_count": 0, "seeds_capped_rate": 0.0,
            "change_unattributed_count": 1, "change_unattributed_rate": 0.5,
            "median_wall_s": 0.2, "build_median_wall_s": 0.5, "build_max_wall_s": 0.6,
            "build_peak_rss_mb_median": 64.0, "build_peak_rss_mb_max": 70.0,
        }
        lsp_impact_ok = {
            **base_impact,
            "micro_recall": 0.6667, "walk_incomplete_count": 1, "walk_incomplete_rate": 0.5,
            "build_median_wall_s": 5.2, "build_max_wall_s": 8.0,
            "build_peak_rss_mb_median": 420.0, "build_peak_rss_mb_max": 512.0,
            "lsp_ran_count": 2, "lsp_ran_rate": 1.0,
            "did_not_run_count": 0, "did_not_run_rate": 0.0, "did_not_run_reasons": {},
            "lsp_edges_added_total": 24, "lsp_edges_added_median": 12.0,
            "lsp_sites_resolved_total": 20, "lsp_reused_files_total": 0,
            "lsp_reused_files_median": 0.0, "lsp_reused_edges_total": 0,
        }
        lsp_blast_dnr = {
            **base_blast,
            "build_median_wall_s": 90.0, "build_max_wall_s": 90.5,
            "build_peak_rss_mb_median": 900.0, "build_peak_rss_mb_max": 1100.0,
            "lsp_ran_count": 0, "lsp_ran_rate": 0.0,
            "did_not_run_count": 2, "did_not_run_rate": 1.0,
            "did_not_run_reasons": {"gopls: timed_out": 2},
            "lsp_edges_added_total": None, "lsp_edges_added_median": None,
            "lsp_sites_resolved_total": None, "lsp_reused_files_total": None,
            "lsp_reused_files_median": None, "lsp_reused_edges_total": None,
        }
        rg_m = {
            "cases": 2, "tp": 5, "fp": 5, "fn": 1,
            "micro_precision": 0.5, "micro_recall": 0.8333, "micro_f1": 0.625,
            "macro_precision": 0.5, "macro_recall": 0.8333, "macro_f1": 0.625,
            "median_wall_s": 0.01,
        }
        lsp_m = {**rg_m, "lsp_ok_count": 2, "lsp_ok_rate": 1.0}
        susp_dm = {
            "cases": 1, "hit_at_1": 1.0, "hit_at_1_count": 1,
            "hit_at_5": 1.0, "hit_at_5_count": 1, "mrr": 1.0,
            "refusal_count": 0, "refusal_rate": 0.0,
            "incomplete_count": 0, "incomplete_rate": 0.0, "median_wall_s": 0.2,
        }
        susp_gb = {**susp_dm, "hit_at_1": 0.0, "hit_at_1_count": 0, "hit_at_5": 0.0, "hit_at_5_count": 0, "mrr": 0.0}

        blast_overall = {
            "devmap_impact": base_impact,
            "devmap_blast": base_blast,
            "devmap_impact_lsp": lsp_impact_ok,
            "devmap_blast_lsp": lsp_blast_dnr,
            "rg": rg_m,
            "lsp": lsp_m,
        }
        susp_overall = {"devmap_suspects": susp_dm, "git_blame_recency": susp_gb}
        summary = {
            "run_id": "test-lsp-run",
            "provenance": {
                "timestamp_utc": "2026-12-16T00:00:00Z",
                "repeats": 1,
                "include_lsp_build": True,
                "load_1m_range": [0.5, 1.2],
                "excluded_owner_repos": ["devcouncil"],
                "repositories": [
                    {"name": "zap", "repo": "uber-go/zap", "language": "go", "pinned_commit": "abc", "lsp_server": "gopls"}
                ],
                "binaries": {"devmap": {"path": "/tmp/devmap", "sha256": "deadbeef"}},
            },
            "blast_radius": {
                "cases": 2,
                "overall": blast_overall,
                "by_repo": {"zap": blast_overall},
            },
            "regression_suspects": {
                "cases": 1,
                "overall": susp_overall,
                "by_repo": {"zap": susp_overall},
            },
            "verdicts": ra.evaluate_verdicts(blast_overall, susp_overall),
        }
        report = ra.render_report(summary)
        self.assertIn("`devmap impact` (`--lsp`)", report)
        self.assertIn("`devmap blast` (`--lsp`)", report)
        self.assertIn("— (did not run)", report)
        self.assertIn("gopls: timed_out", report)
        self.assertIn("--include-lsp-build", report)


if __name__ == "__main__":
    unittest.main()
