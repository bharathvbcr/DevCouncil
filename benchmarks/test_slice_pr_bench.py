#!/usr/bin/env python3
"""Unit tests for benchmarks/slice_pr_bench.py."""
from __future__ import annotations

import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import slice_pr_bench as bench  # noqa: E402


class SlicePrBenchTests(unittest.TestCase):
    def test_estimate_tokens_ceiling_division(self) -> None:
        self.assertEqual(bench.estimate_tokens(0), 0)
        self.assertEqual(bench.estimate_tokens(1), 1)
        self.assertEqual(bench.estimate_tokens(4), 1)
        self.assertEqual(bench.estimate_tokens(5), 2)

    def test_percentile_interpolation(self) -> None:
        vals = [10.0, 20.0, 30.0, 40.0, 50.0]
        self.assertEqual(bench.percentile(vals, 50.0), 30.0)
        self.assertEqual(bench.percentile(vals, 0.0), 10.0)
        self.assertEqual(bench.percentile(vals, 100.0), 50.0)
        self.assertAlmostEqual(bench.percentile(vals, 95.0), 48.0)

    def test_reduction_ratio(self) -> None:
        self.assertEqual(bench.reduction_ratio(2000, 10000), 0.8)
        self.assertIsNone(bench.reduction_ratio(100, 0))

    def test_evaluate_defect_recall_explicit_markers(self) -> None:
        report = {
            "hunks": [{"file_path": "src/auth.rs", "patch": "@@ -1 +1 @@\n-allow()\n+check_token()"}],
            "symbols": [{"qualified_name": "src/auth.rs::verify", "body": "fn verify() { check_token() }"}],
            "callers": [],
            "callees": [],
        }
        full_diff = "diff --git a/src/auth.rs b/src/auth.rs\n+check_token()\n"
        res = bench.evaluate_defect_recall(
            report=report,
            full_diff_text=full_diff,
            changed_paths=["src/auth.rs"],
            defect_markers=["check_token()"],
        )
        self.assertEqual(res["mode"], "explicit_defect_markers")
        self.assertEqual(res["slice_recall"], 1.0)
        self.assertEqual(res["parity_ratio"], 1.0)


if __name__ == "__main__":
    unittest.main()
