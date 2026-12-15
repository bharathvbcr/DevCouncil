"""Unit tests for the PR context slicing benchmark harness."""
from __future__ import annotations

import json
import stat
import tempfile
import unittest
from pathlib import Path

import pr_slice_bench


class PRSliceBenchTests(unittest.TestCase):
    def test_validate_devmap_binary_enforces_outside_repo_and_executable(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo = root / "repo"
            repo.mkdir()
            in_repo_bin = repo / "devmap"
            in_repo_bin.write_text("#!/bin/sh\nexit 0\n")
            in_repo_bin.chmod(in_repo_bin.stat().st_mode | stat.S_IXUSR)
            with self.assertRaises(ValueError):
                pr_slice_bench._validate_devmap_binary(repo, in_repo_bin)

            ext_non_exec = root / "devmap_noexec"
            ext_non_exec.write_text("#!/bin/sh\nexit 0\n")
            ext_non_exec.chmod(0o644)
            with self.assertRaises(ValueError):
                pr_slice_bench._validate_devmap_binary(repo, ext_non_exec)

            ext_bin = root / "devmap"
            ext_bin.write_text("#!/bin/sh\nexit 0\n")
            ext_bin.chmod(ext_bin.stat().st_mode | stat.S_IXUSR)
            self.assertEqual(pr_slice_bench._validate_devmap_binary(repo, ext_bin), ext_bin.resolve())

    def test_estimate_tokens_matches_go_formula(self) -> None:
        self.assertEqual(pr_slice_bench.estimate_tokens(""), 0)
        self.assertEqual(pr_slice_bench.estimate_tokens("a"), 1)
        self.assertEqual(pr_slice_bench.estimate_tokens("abcd"), 1)
        self.assertEqual(pr_slice_bench.estimate_tokens("abcde"), 2)

    def test_fixtures_achieve_70_to_90_percent_token_reduction_and_high_recall(self) -> None:
        results = [pr_slice_bench.pack_fixture_slice(f) for f in pr_slice_bench.build_fixtures()]
        self.assertEqual(len(results), 3)
        for res in results:
            self.assertLessEqual(res["tokens_used"], res["token_budget"])
            self.assertGreaterEqual(res["token_reduction_vs_full_file_pct"], 70.0)
            self.assertLess(res["token_reduction_vs_full_file_pct"], 100.0)
            self.assertEqual(res["defect_recall"], 1.0, f"missed defect markers in {res['fixture']}")

    def test_large_sweep_marks_truncated_and_tracks_omitted_seeds(self) -> None:
        sweep = [f for f in pr_slice_bench.build_fixtures() if f.name == "large_sweep_40_symbols"][0]
        res = pr_slice_bench.pack_fixture_slice(sweep)
        self.assertTrue(res["truncated"])
        self.assertEqual(res["explore_attempted"], 8)
        self.assertEqual(res["explore_omitted"], 32)
        self.assertGreaterEqual(res["token_reduction_vs_full_diff_pct"], 70.0)

    def test_cli_fixture_mode_writes_summary_json(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out_dir = Path(tmp) / "bench_out"
            rc = pr_slice_bench.main(["--mode", "fixture", "--rounds", "2", "--explore-queries", "4", "--out", str(out_dir)])
            self.assertEqual(rc, 0)
            summary = json.loads((out_dir / "summary.json").read_text())
            self.assertEqual(summary["mode"], "fixture")
            self.assertGreater(summary["explore_n_plus_1_overhead"]["warm_speedup_x"], 1.0)
            self.assertGreaterEqual(summary["summary"]["mean_token_reduction_vs_full_file_pct"], 70.0)


if __name__ == "__main__":
    unittest.main()
