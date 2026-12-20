#!/usr/bin/env python3
"""Unit and determinism tests for the offline semantic-conflict benchmark."""

from __future__ import annotations

import json
import tempfile
import unittest
from pathlib import Path

import run_benchmark as bench


class TestSemanticConflictCorpus(unittest.TestCase):
    def setUp(self) -> None:
        self.corpus = json.loads(bench.DEFAULT_CORPUS.read_text(encoding="utf-8"))
        self.cases = self.corpus["cases"]

    def test_corpus_has_multi_language_balanced_coverage(self) -> None:
        languages = {c["language"] for c in self.cases}
        self.assertGreaterEqual(len(languages), 3)
        self.assertEqual(languages, {"rust", "go", "typescript"})
        positives = [c for c in self.cases if c["label"] == "semantic_conflict"]
        negatives = [c for c in self.cases if c["label"] == "clean_merge"]
        self.assertGreaterEqual(len(positives), 10)
        self.assertGreaterEqual(len(negatives), 10)
        ids = [c["id"] for c in self.cases]
        self.assertEqual(len(ids), len(set(ids)), "duplicate case IDs in corpus")

    def test_every_case_merges_cleanly_under_git_merge_tree(self) -> None:
        with tempfile.TemporaryDirectory(prefix="semconflict-test-") as tmp:
            tmp_path = Path(tmp)
            for case in self.cases:
                repo, _base = bench.materialize_case_repo(case, tmp_path)
                conflict, timed_out, _lat = bench.eval_git_merge_tree(repo)
                self.assertFalse(timed_out, f"git merge-tree timed out on {case['id']}")
                self.assertFalse(
                    conflict,
                    f"corpus case {case['id']} must merge cleanly under git merge-tree",
                )

    def test_metrics_computation(self) -> None:
        evals = [
            bench.CaseEval("a", "rust", "semantic_conflict", "c", True, False, False, "r", 10.0),
            bench.CaseEval("b", "rust", "semantic_conflict", "c", False, False, False, None, 20.0),
            bench.CaseEval("c", "go", "clean_merge", "n", True, False, False, "r", 30.0),
            bench.CaseEval("d", "go", "clean_merge", "n", False, False, False, None, 40.0),
        ]
        m = bench.compute_metrics(evals)
        self.assertEqual(m["tp"], 1)
        self.assertEqual(m["fn"], 1)
        self.assertEqual(m["fp"], 1)
        self.assertEqual(m["tn"], 1)
        self.assertAlmostEqual(m["precision"], 0.5)
        self.assertAlmostEqual(m["recall"], 0.5)
        self.assertAlmostEqual(m["f1"], 0.5)
        self.assertAlmostEqual(m["fpr"], 0.5)
        self.assertAlmostEqual(m["median_latency_ms"], 25.0)


class TestHistoricalOssCorpusV2(unittest.TestCase):
    V2_PATH = bench.SCRIPT_DIR / "corpus_v2_historical.json"

    def setUp(self) -> None:
        self.corpus = json.loads(self.V2_PATH.read_text(encoding="utf-8"))
        self.cases = self.corpus["cases"]

    def test_v2_historical_corpus_has_provenance_and_multi_language_coverage(self) -> None:
        self.assertEqual(self.corpus["schema_version"], 2)
        self.assertEqual(self.corpus["corpus_id"], "devmap-semantic-conflict-v2-historical")
        languages = {c["language"] for c in self.cases}
        self.assertEqual(languages, {"rust", "go", "typescript"})
        ids = [c["id"] for c in self.cases]
        self.assertEqual(len(ids), len(set(ids)), "duplicate case IDs in v2 corpus")
        required_prov = {
            "repo",
            "repo_url",
            "merge_commit",
            "base_sha",
            "left_sha",
            "right_sha",
            "test_command",
            "ground_truth_evidence",
        }
        for c in self.cases:
            self.assertIn("provenance", c, f"missing provenance on {c['id']}")
            self.assertTrue(required_prov.issubset(c["provenance"].keys()))
            self.assertNotIn("bharathvbcr", c["provenance"]["repo"].lower())

    def test_v2_every_case_merges_cleanly_under_git_merge_tree(self) -> None:
        with tempfile.TemporaryDirectory(prefix="semconflict-v2-test-") as tmp:
            tmp_path = Path(tmp)
            for case in self.cases:
                repo, _base = bench.materialize_case_repo(case, tmp_path)
                conflict, timed_out, _lat = bench.eval_git_merge_tree(repo)
                self.assertFalse(timed_out, f"git merge-tree timed out on {case['id']}")
                self.assertFalse(
                    conflict,
                    f"v2 historical case {case['id']} must merge cleanly under git merge-tree",
                )


if __name__ == "__main__":
    unittest.main()
