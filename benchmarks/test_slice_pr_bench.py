#!/usr/bin/env python3
"""Unit tests for benchmarks/slice_pr_bench.py."""
from __future__ import annotations

import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import slice_pr_bench as bench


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

    def test_safe_case_slug_and_scratch_containment(self) -> None:
        import tempfile

        slug = bench.safe_case_slug("../../escape/evil")
        self.assertNotIn("..", slug)
        self.assertNotIn("/", slug)
        with tempfile.TemporaryDirectory() as tmp:
            scratch = Path(tmp) / "scratch"
            scratch.mkdir()
            safe = bench.safe_scratch_path(scratch, f"wt-{slug}-deadbeef")
            self.assertTrue(safe.is_relative_to(scratch.resolve()))
            with self.assertRaises(ValueError):
                bench.safe_scratch_path(scratch, "..", "outside")

    def test_aggregate_summary_separates_file_coverage_from_defect_recall(self) -> None:
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            fake_bin = Path(tmp) / "devmap"
            fake_bin.write_text("#!/bin/sh\n")
            records = [
                {
                    "full_file_tokens": 1000,
                    "full_diff_tokens": 500,
                    "slice_pr_tokens": 100,
                    "defect_recall": {"mode": "changed_file_coverage", "parity_ratio": 1.0},
                    "samples_s": [0.1],
                }
            ]
            summary = bench.aggregate_summary(
                devmap_bin=fake_bin,
                repo=Path(tmp),
                budget=8000,
                depth=3,
                max_hunks=64,
                rounds=1,
                records=records,
            )
            self.assertIsNone(summary["defect_recall_parity"])
            self.assertEqual(summary["changed_file_coverage_parity"]["mean"], 1.0)


if __name__ == "__main__":
    unittest.main()
