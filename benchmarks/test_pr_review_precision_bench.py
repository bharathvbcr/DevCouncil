#!/usr/bin/env python3
"""Regression tests for the PR-review precision, recall, and F1 benchmark harness."""
from __future__ import annotations

import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

BENCH_DIR = Path(__file__).resolve().parent
sys.path.insert(0, str(BENCH_DIR))

import pr_review_precision_bench as bench


class TestPRReviewPrecisionBench(unittest.TestCase):
    def test_deterministic_json_across_runs(self) -> None:
        rep1 = bench.run_benchmark(mode="compare")
        rep2 = bench.run_benchmark(mode="compare")
        s1 = json.dumps(rep1, sort_keys=True)
        s2 = json.dumps(rep2, sort_keys=True)
        self.assertEqual(s1, s2)

    def test_sarif_and_learnings_improve_precision_recall_and_f1(self) -> None:
        comp = bench.run_benchmark(mode="compare")
        base = comp["baseline"]["overall"]
        enh = comp["sarif_learnings"]["overall"]

        # Baseline misses 2 SARIF-only security bugs (FN=2) and has 3 style FPs.
        self.assertEqual(base["true_positives"], 5)
        self.assertEqual(base["false_positives"], 3)
        self.assertEqual(base["false_negatives"], 2)
        self.assertEqual(comp["baseline"]["false_positives_by_category"]["style"], 3)

        # Enhanced recovers both SARIF bugs and suppresses all 3 learned style FPs.
        self.assertEqual(enh["true_positives"], 7)
        self.assertEqual(enh["false_positives"], 0)
        self.assertEqual(enh["false_negatives"], 0)
        self.assertEqual(enh["precision"], 1.0)
        self.assertEqual(enh["recall"], 1.0)
        self.assertEqual(enh["f1"], 1.0)
        self.assertGreater(comp["comparison"]["precision_delta"], 0.0)
        self.assertGreater(comp["comparison"]["recall_delta"], 0.0)
        self.assertGreater(comp["comparison"]["f1_delta"], 0.0)
        self.assertEqual(comp["comparison"]["false_positives_reduced"], 3)

    def test_external_predictions_scoring_and_cli_outputs(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            pred_path = Path(td) / "preds.json"
            out_path = Path(td) / "report.json"
            preds = {
                "sec-001-sqli": [
                    {
                        "file": "backend/users/store.go",
                        "line": 40,  # within default tolerance of 39
                        "category": "security",
                        "severity": "blocker",
                    }
                ],
                "noise-001-test-helper-docs": [
                    {
                        "file": "backend/storage/store_test.go",
                        "line": 10,
                        "category": "style",
                        "severity": "nit",
                    }
                ],
            }
            pred_path.write_text(json.dumps(preds), encoding="utf-8")

            proc = subprocess.run(
                [
                    sys.executable,
                    str(BENCH_DIR / "pr_review_precision_bench.py"),
                    "--predictions",
                    str(pred_path),
                    "--format",
                    "summary",
                    "--out",
                    str(out_path),
                ],
                capture_output=True,
                text=True,
                check=True,
            )
            self.assertIn("Precision=0.5000", proc.stdout)
            self.assertIn("Per-category breakdown:", proc.stdout)

            saved = json.loads(out_path.read_text(encoding="utf-8"))
            self.assertEqual(saved["overall"]["true_positives"], 1)
            self.assertEqual(saved["overall"]["false_positives"], 1)
            self.assertEqual(saved["overall"]["false_negatives"], 6)
            self.assertEqual(saved["false_positives_by_category"]["style"], 1)


if __name__ == "__main__":
    unittest.main()
