#!/usr/bin/env python3
"""Unit and determinism tests for the offline semantic-conflict benchmark."""

from __future__ import annotations

import json
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

_SCRIPT_DIR = Path(__file__).resolve().parent
if str(_SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(_SCRIPT_DIR))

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


class TestHistoricalOssCorpusV3(unittest.TestCase):
    V2_PATH = bench.SCRIPT_DIR / "corpus_v2_historical.json"
    V3_PATH = bench.SCRIPT_DIR / "corpus_v3_historical.json"
    V3_REPORT_PATH = bench.SCRIPT_DIR / "report_v3_historical_post_pr876.json"

    def setUp(self) -> None:
        self.v2_corpus = json.loads(self.V2_PATH.read_text(encoding="utf-8"))
        self.corpus = json.loads(self.V3_PATH.read_text(encoding="utf-8"))
        self.cases = self.corpus["cases"]

    def test_v3_schema_provenance_non_owner_and_multilang_positives(self) -> None:
        self.assertEqual(self.corpus["schema_version"], 3)
        self.assertEqual(self.corpus["corpus_id"], "devmap-semantic-conflict-v3-historical")

        ids = [c["id"] for c in self.cases]
        self.assertEqual(len(ids), len(set(ids)), "duplicate case IDs in v3 corpus")

        v2_ids = {c["id"] for c in self.v2_corpus["cases"]}
        self.assertTrue(
            v2_ids.issubset(set(ids)),
            f"v3 corpus missing v2 case IDs: {sorted(v2_ids - set(ids))}",
        )
        self.assertGreaterEqual(len(self.cases), len(v2_ids) + 5)

        languages = {c["language"] for c in self.cases}
        self.assertEqual(languages, {"rust", "go", "typescript"})

        positives_by_lang: dict[str, int] = {"rust": 0, "go": 0, "typescript": 0}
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
            prov = c["provenance"]
            self.assertTrue(
                required_prov.issubset(prov.keys()),
                f"incomplete provenance on {c['id']}: missing {required_prov - set(prov.keys())}",
            )
            for key in required_prov:
                self.assertTrue(str(prov[key]).strip(), f"empty provenance.{key} on {c['id']}")
            self.assertNotIn("bharathvbcr", prov["repo"].lower())
            self.assertNotIn("bharathvbcr", prov["repo_url"].lower())
            if c["label"] == "semantic_conflict":
                positives_by_lang[c["language"]] += 1

        self.assertGreaterEqual(sum(positives_by_lang.values()), 6)
        for lang, count in positives_by_lang.items():
            self.assertGreaterEqual(
                count,
                1,
                f"v3 corpus must include at least 1 semantic_conflict case for {lang}",
            )

    def test_v3_every_case_merges_cleanly_under_git_merge_tree(self) -> None:
        with tempfile.TemporaryDirectory(prefix="semconflict-v3-test-") as tmp:
            tmp_path = Path(tmp)
            for case in self.cases:
                repo, _base = bench.materialize_case_repo(case, tmp_path)
                conflict, timed_out, _lat = bench.eval_git_merge_tree(repo)
                self.assertFalse(timed_out, f"git merge-tree timed out on {case['id']}")
                self.assertFalse(
                    conflict,
                    f"v3 historical case {case['id']} must merge cleanly under git merge-tree",
                )

    def test_v3_post_pr876_report_records_5_repeats_and_advisory_links(self) -> None:
        report = json.loads(self.V3_REPORT_PATH.read_text(encoding="utf-8"))
        self.assertEqual(report["corpus_id"], "devmap-semantic-conflict-v3-historical")
        self.assertEqual(report["repeats"], 5)
        self.assertEqual(report["cases_total"], len(self.cases))
        self.assertIn("baseline", report["arms"])
        overall = report["arms"]["baseline"]["overall"]
        self.assertEqual(overall["timeout_rate"], 0.0)
        self.assertIn("advisory_links_total", overall)
        self.assertIn("advisory_cases_count", overall)
        self.assertEqual(len(overall["repeat_medians_ms"]), 5)


class TestBenchmarkRunnerExtensions(unittest.TestCase):
    def test_resolve_arms_filtering_and_validation(self) -> None:
        self.assertEqual(bench.resolve_arms(None), list(bench.ARMS))
        self.assertEqual(bench.resolve_arms(["baseline"]), [("baseline", "0")])
        self.assertEqual(
            bench.resolve_arms(["git_merge_tree,baseline", "baseline"]),
            [("git_merge_tree", None), ("baseline", "0")],
        )
        with self.assertRaises(ValueError):
            bench.resolve_arms(["baseline", "not_a_real_arm"])

    def test_advisory_links_tracking_in_eval_and_metrics(self) -> None:
        mock_payload = json.dumps(
            {
                "answer": {
                    "status": "ok",
                    "has_conflicts": False,
                    "conflict_matrix": [],
                    "advisory_links": [
                        {"from": "a", "to": "b", "relation": "caller_callee_1hop"},
                        {"from": "c", "to": "d", "relation": "caller_callee_1hop"},
                    ],
                }
            }
        )
        with mock.patch.object(
            bench, "run_cmd", return_value=(0, mock_payload, "", False, 12.5)
        ):
            pred, timed_out, degraded, rel, lat, adv_count = bench.eval_devmap_arm(
                Path("/fake/devmap"), Path("/fake/repo"), Path("/fake/db"), "abc123", "0"
            )
        self.assertFalse(pred)
        self.assertFalse(timed_out)
        self.assertFalse(degraded)
        self.assertIsNone(rel)
        self.assertAlmostEqual(lat, 12.5)
        self.assertEqual(adv_count, 2)

        evals = [
            bench.CaseEval("a", "rust", "semantic_conflict", "c", True, False, False, "r", 10.0, 0),
            bench.CaseEval("b", "typescript", "clean_merge", "n", False, False, False, None, 20.0, 2),
            bench.CaseEval("c", "go", "clean_merge", "n", False, False, False, None, 30.0, 1),
        ]
        m = bench.compute_metrics(evals)
        self.assertEqual(m["advisory_links_total"], 3)
        self.assertEqual(m["advisory_cases_count"], 2)

    def test_compute_deltas_handles_subset_of_arms(self) -> None:
        subset = {"baseline": {"overall": {"f1": 0.8, "fpr": 0.125}}}
        self.assertEqual(bench.compute_deltas(subset), {})

    def test_evaluate_thresholds_pass_and_fail(self) -> None:
        report = {
            "arms": {
                "git_merge_tree": {
                    "overall": {"fpr": 0.0, "recall": 0.0, "timeout_rate": 0.0}
                },
                "baseline": {
                    "overall": {"fpr": 0.125, "recall": 1.0, "timeout_rate": 0.0}
                },
            }
        }
        # Passing thresholds (git_merge_tree recall=0.0 must not trigger failure when baseline is present).
        self.assertEqual(
            bench.evaluate_thresholds(report, max_fpr=0.125, min_recall=1.0, max_timeout_rate=0.0),
            [],
        )
        # Breaching --max-fpr
        fpr_fail = bench.evaluate_thresholds(report, max_fpr=0.10)
        self.assertEqual(len(fpr_fail), 1)
        self.assertIn("--max-fpr", fpr_fail[0])

        # Breaching --min-recall
        report_low_rec = {
            "arms": {
                "baseline": {"overall": {"fpr": 0.125, "recall": 0.5, "timeout_rate": 0.0}}
            }
        }
        rec_fail = bench.evaluate_thresholds(report_low_rec, min_recall=0.8)
        self.assertEqual(len(rec_fail), 1)
        self.assertIn("--min-recall", rec_fail[0])

        # Breaching --max-timeout-rate
        report_timeout = {
            "arms": {
                "baseline": {"overall": {"fpr": 0.0, "recall": 1.0, "timeout_rate": 0.05}}
            }
        }
        to_fail = bench.evaluate_thresholds(report_timeout, max_timeout_rate=0.0)
        self.assertEqual(len(to_fail), 1)
        self.assertIn("--max-timeout-rate", to_fail[0])


if __name__ == "__main__":
    unittest.main()
