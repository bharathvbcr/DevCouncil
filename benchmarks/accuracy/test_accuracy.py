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

    def test_compute_spread_min_median_max_p90(self) -> None:
        spread = ra.compute_spread([0.1, 0.2, 0.3, 0.4, 1.0])
        self.assertEqual(spread["min"], 0.1)
        self.assertEqual(spread["median"], 0.3)
        self.assertEqual(spread["max"], 1.0)
        self.assertAlmostEqual(spread["p90"], 0.76, places=4)

    def test_run_accuracy_repeats_writes_spread_to_summary_json(self) -> None:
        import subprocess
        import tempfile
        from unittest import mock

        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            corpus_path = root / "corpus.json"
            corpus_path.write_text(json.dumps({
                "schema_version": 1,
                "repositories": [
                    {
                        "name": "demo",
                        "repo": "example/demo",
                        "url": "https://github.com/example/demo.git",
                        "language": "rust",
                        "extensions": [".rs"],
                        "pinned_commit": "a" * 40,
                        "lsp_server": "rust-analyzer",
                    }
                ],
            }))
            cases_dir = root / "cases"
            cases_dir.mkdir()
            (cases_dir / "blast_cases.json").write_text(json.dumps([
                {
                    "case_id": "demo-blast-001",
                    "repo": "demo",
                    "commit": "b" * 40,
                    "parent_commit": "a" * 40,
                    "symbol": "compute_total",
                    "def_file": "src/lib.rs",
                    "def_line": 10,
                    "def_col": 7,
                    "ground_truth_caller_files": ["src/caller.rs"],
                }
            ]))
            (cases_dir / "suspects_cases.json").write_text(json.dumps([
                {
                    "case_id": "demo-suspect-001",
                    "repo": "demo",
                    "until_commit": "c" * 40,
                    "since_commit": "a" * 40,
                    "culprit_commit": "b" * 40,
                    "symptom_symbol": "compute_total",
                    "symptom_file": "src/lib.rs",
                }
            ]))
            fake_devmap = root / "devmap"
            fake_devmap.write_text("#!/bin/sh\nexit 0\n")
            fake_devmap.chmod(0o755)
            repos_dir = root / "repos"
            (repos_dir / "demo").mkdir(parents=True)
            out_dir = root / "out-run"

            ok_proc = subprocess.CompletedProcess(args=["ok"], returncode=0, stdout="", stderr="")
            impact_walls = iter([0.10, 0.11, 0.20, 0.21, 0.40, 0.41])
            susp_walls = iter([0.05, 0.15, 0.35])

            def fake_impact(*_a, **_kw):
                w = next(impact_walls)
                return {
                    "query": "src/lib.rs::compute_total",
                    "files": ["src/caller.rs"],
                    "namesake_files": [],
                    "files_with_namesakes": ["src/caller.rs"],
                    "namesake_sites_count": 0,
                    "namesake_classifications": {},
                    "namesake_sample_sites": [],
                    "items": 1,
                    "walk_incomplete": False,
                    "walk_incomplete_reason": None,
                    "unavailable": False,
                    "truncated": False,
                    "wall_s": w,
                }

            def fake_blast(*_a, **_kw):
                return {
                    "files": ["src/caller.rs"],
                    "seeded_caller_files": [],
                    "complete": True,
                    "walk_incomplete": False,
                    "seeds_capped": False,
                    "change_unattributed": False,
                    "unavailable": [],
                    "walk_caveats": [],
                    "seeds": 1,
                    "wall_s": 0.12,
                }

            def fake_suspects(*_a, **_kw):
                return {
                    "query": "src/lib.rs::compute_total",
                    "ranked_commits": ["b" * 40],
                    "complete": True,
                    "refused": False,
                    "waylode_available": True,
                    "waylode_walk_incomplete": False,
                    "unavailable": [],
                    "cone_size": 1,
                    "blamed_symbols": 1,
                    "wall_s": next(susp_walls),
                }

            with (
                mock.patch.object(ra, "run_cmd", return_value=ok_proc),
                mock.patch.object(ra, "ensure_clean_checkout"),
                mock.patch.object(ra, "resolve_lsp_binary", return_value=None),
                mock.patch.object(ra, "run_devmap_impact", side_effect=fake_impact),
                mock.patch.object(ra, "run_devmap_blast", side_effect=fake_blast),
                mock.patch.object(ra, "run_devmap_blast_at", side_effect=fake_blast),
                mock.patch.object(
                    ra,
                    "run_rg_baseline",
                    return_value={"files": ["src/caller.rs"], "wall_s": 0.02},
                ),
                mock.patch.object(
                    ra,
                    "run_git_blame_recency",
                    return_value={"ranked_commits": ["d" * 40], "complete": True, "refused": False, "wall_s": 0.03},
                ),
                mock.patch.object(ra, "run_devmap_suspects", side_effect=fake_suspects),
            ):
                rc = ra.main([
                    "--corpus", str(corpus_path),
                    "--repos-dir", str(repos_dir),
                    "--devmap", str(fake_devmap),
                    "--cases-dir", str(cases_dir),
                    "--out", str(out_dir),
                    "--repeats", "3",
                ])
            self.assertEqual(rc, 0)
            summary = json.loads((out_dir / "summary.json").read_text())
            self.assertEqual(summary["provenance"]["repeats"], 3)
            self.assertEqual(summary["provenance"]["corpus_scale"]["total_measurements"], 6)
            for arm in ("devmap_impact", "devmap_blast", "rg", "lsp"):
                spread = summary["blast_radius"]["overall"][arm]["spread"]
                for metric in ("micro_recall", "micro_precision", "micro_f1", "macro_recall", "median_wall_s", "wall_s"):
                    self.assertEqual(set(spread[metric].keys()), {"min", "median", "max", "p90"})
            impact_wall = summary["blast_radius"]["overall"]["devmap_impact"]["spread"]["wall_s"]
            self.assertEqual(impact_wall["min"], 0.1)
            self.assertEqual(impact_wall["median"], 0.2)
            self.assertEqual(impact_wall["max"], 0.4)
            self.assertGreaterEqual(impact_wall["p90"], impact_wall["median"])
            susp_spread = summary["regression_suspects"]["overall"]["devmap_suspects"]["spread"]
            self.assertEqual(set(susp_spread["hit_at_5"].keys()), {"min", "median", "max", "p90"})
            self.assertEqual(susp_spread["wall_s"]["min"], 0.05)
            self.assertEqual(susp_spread["wall_s"]["max"], 0.35)
            lines = [json.loads(ln) for ln in (out_dir / "measurements.jsonl").read_text().splitlines() if ln.strip()]
            self.assertEqual(len(lines), 6)
            self.assertEqual(sorted({row["repeat"] for row in lines}), [1, 2, 3])

    def test_resolve_output_dir_refuses_to_overwrite_frozen_result_dir(self) -> None:
        import tempfile

        with tempfile.TemporaryDirectory() as td:
            results_root = Path(td) / "results" / "accuracy"
            frozen = results_root / "20261216-multirepo"
            frozen.mkdir(parents=True)
            (frozen / "summary.json").write_text("{}\n")
            with self.assertRaises(SystemExit):
                ra.resolve_output_dir(frozen, results_root=results_root)
            auto_dir = ra.resolve_output_dir(None, results_root=results_root)
            self.assertEqual(auto_dir.parent, results_root.resolve())
            self.assertFalse(auto_dir.exists())

    def test_corpus_schema_and_covers_all_recall_keys(self) -> None:
        import re

        repo_root = Path(__file__).resolve().parent.parent.parent
        corpus = json.loads((Path(__file__).resolve().parent / "corpus.json").read_text())
        self.assertEqual(corpus.get("schema_version"), 1)
        repos = corpus.get("repositories")
        self.assertIsInstance(repos, list)

        seen_names: set[str] = set()
        covered_languages: set[str] = set()
        required_fields = {"name", "repo", "url", "language", "extensions", "pinned_commit", "lsp_server"}
        for entry in repos:
            self.assertTrue(required_fields.issubset(entry.keys()), f"missing fields in {entry}")
            self.assertNotIn(entry["name"], seen_names, f"duplicate repo name: {entry['name']}")
            seen_names.add(entry["name"])
            self.assertRegex(entry["pinned_commit"], r"^[0-9a-f]{40}$")
            self.assertTrue(entry["url"].startswith("https://github.com/"))
            self.assertIsInstance(entry["extensions"], list)
            self.assertGreater(len(entry["extensions"]), 0)
            for forbidden in ra.EXCLUDED_OWNER_REPOS:
                self.assertNotIn(forbidden, entry["repo"].lower())
                self.assertNotEqual(forbidden, entry["name"].lower())
            covered_languages.add(entry["language"])

        rs_src = (repo_root / "rust" / "devmap-analyze" / "tests" / "real_corpus_accuracy.rs").read_text()
        m = re.search(r"const\s+RECALL_KEYS\s*:\s*\[&str;\s*\d+\]\s*=\s*\[(.*?)\];", rs_src, re.S)
        self.assertIsNotNone(m, "RECALL_KEYS declaration not found in real_corpus_accuracy.rs")
        recall_keys = re.findall(r'"([^"]+)"', m.group(1))
        self.assertEqual(len(recall_keys), 9)

        def recall_key_to_language(key: str) -> str:
            return "rust" if key.startswith("rust_") else key

        expected_languages = {recall_key_to_language(k) for k in recall_keys}
        missing = sorted(expected_languages - covered_languages)
        self.assertEqual(
            missing,
            [],
            f"corpus.json is missing repositories for RECALL_KEYS language families: {missing}",
        )


if __name__ == "__main__":
    unittest.main()
