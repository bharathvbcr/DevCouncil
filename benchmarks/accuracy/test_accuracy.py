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

    def test_parse_impact_output_extracts_unresolved_namesakes(self) -> None:
        payload = {
            "resolution": "Available",
            "items": [
                {"source_file": "src/caller.rs"},
                {"source_file": "src/def.rs"},
            ],
            "unresolved_namesakes": {
                "sites": [
                    {
                        "source_file": "src/other.rs",
                        "callee_name": "foo",
                        "receiver": "x",
                        "classification": "untyped_receiver",
                    },
                    {
                        "source_file": "src/def.rs",
                        "callee_name": "foo",
                        "receiver": None,
                        "classification": "untyped_receiver",
                    },
                ],
                "sites_omitted": 2,
            },
            "walk_incomplete": "1 unresolved call site(s)",
            "truncated": False,
        }
        parsed = ra._parse_impact_output(payload, "src/def.rs", "src/def.rs::foo", 0.05)
        self.assertEqual(parsed["files"], ["src/caller.rs"])
        self.assertEqual(parsed["namesake_files"], ["src/other.rs"])
        self.assertEqual(parsed["files_with_namesakes"], ["src/caller.rs", "src/other.rs"])
        self.assertEqual(parsed["namesake_sites_count"], 4)
        self.assertEqual(parsed["namesake_classifications"], {"untyped_receiver": 2})

    def test_parse_blast_output_tracks_benign_unattributed_and_seeded_callers(self) -> None:
        payload = {
            "complete": True,
            "unavailable": [],
            "unattributed": [
                {
                    "path": "src/def.rs",
                    "start_line": 1,
                    "end_line": 1,
                    "reason": {"kind": "outside_every_symbol", "non_symbol_kind": "comment"},
                }
            ],
            "walk_caveats": [
                {"kind": "seed_without_inbound_edges", "message": "1 seeded symbol(s)"}
            ],
            "seeds": [
                {"file_path": "src/def.rs", "qualified_name": "src/def.rs::foo"},
                {"file_path": "src/edited_caller.rs", "qualified_name": "src/edited_caller.rs::bar"},
            ],
            "impacted": [
                {"file_path": "src/unchanged_caller.rs", "qualified_name": "src/unchanged_caller.rs::baz"},
            ],
            "files": [
                {"path": "src/def.rs", "changed": True},
                {"path": "src/edited_caller.rs", "changed": True},
                {"path": "src/unchanged_caller.rs", "changed": False},
            ],
        }
        parsed = ra._parse_blast_output(payload, "src/def.rs", 0.12)
        self.assertTrue(parsed["complete"])
        self.assertFalse(parsed["change_unattributed"])
        self.assertEqual(parsed["files"], ["src/unchanged_caller.rs"])
        self.assertEqual(parsed["seeded_caller_files"], ["src/edited_caller.rs"])
        self.assertEqual(parsed["walk_caveats"], ["seed_without_inbound_edges"])

    def test_run_devmap_suspects_retains_ambiguous_bare_fallback(self) -> None:
        from unittest import mock
        import subprocess
        from pathlib import Path

        primary_proc = subprocess.CompletedProcess(
            args=["devmap"],
            returncode=0,
            stdout='{"complete": false, "suspects": [], "unavailable": [{"kind": "symptom_not_found"}]}',
            stderr="",
        )
        fallback_proc = subprocess.CompletedProcess(
            args=["devmap"],
            returncode=0,
            stdout='{"complete": false, "suspects": [], "unavailable": [{"kind": "symptom_ambiguous"}]}',
            stderr="",
        )
        with mock.patch.object(ra, "run_cmd", side_effect=[primary_proc, fallback_proc]):
            res = ra.run_devmap_suspects(
                Path("devmap"), Path("db"), Path("wt"), "Enabled", "a.go", "abc123"
            )
        self.assertEqual(res["query"], "Enabled")
        self.assertEqual(res["unavailable"], ["symptom_ambiguous"])
        self.assertFalse(res["refused"])


if __name__ == "__main__":
    unittest.main()
