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

    def test_wall_spread_stats_edge_cases(self) -> None:
        single = ra.compute_wall_stats([0.25])
        self.assertAlmostEqual(single["wall_min_s"], 0.25)
        self.assertAlmostEqual(single["wall_median_s"], 0.25)
        self.assertAlmostEqual(single["wall_max_s"], 0.25)
        self.assertAlmostEqual(single["wall_iqr_s"], 0.0)

        triple = ra.compute_wall_stats([0.4, 0.1, 0.2])
        self.assertAlmostEqual(triple["wall_min_s"], 0.1)
        self.assertAlmostEqual(triple["wall_median_s"], 0.2)
        self.assertAlmostEqual(triple["wall_max_s"], 0.4)
        self.assertAlmostEqual(triple["wall_iqr_s"], 0.15)
        self.assertEqual(triple["wall_samples_s"], [0.4, 0.1, 0.2])

        arm_spread = ra.summarize_wall_spread([0.1, 0.2, 0.4, 0.5, 0.9])
        self.assertAlmostEqual(arm_spread["min_wall_s"], 0.1)
        self.assertAlmostEqual(arm_spread["median_wall_s"], 0.4)
        self.assertAlmostEqual(arm_spread["max_wall_s"], 0.9)
        self.assertAlmostEqual(arm_spread["iqr_wall_s"], 0.3)

    def test_repeats_cli_and_summary_spread_stats(self) -> None:
        import subprocess
        import tempfile
        from unittest import mock

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repos_dir = root / "repos"
            repo_dir = repos_dir / "sample-repo"
            repo_dir.mkdir(parents=True)

            # Initialize a tiny valid git repo with two commits.
            def git(*args: str) -> str:
                proc = subprocess.run(
                    ["git", "-C", str(repo_dir), *args],
                    check=True,
                    capture_output=True,
                    text=True,
                )
                return proc.stdout.strip()

            git("init")
            git("config", "user.email", "test@example.com")
            git("config", "user.name", "Test")
            (repo_dir / "lib.rs").write_text("pub fn target() {}\n")
            (repo_dir / "caller.rs").write_text("fn use_it() { target(); }\n")
            git("add", ".")
            git("commit", "-m", "parent")
            parent_sha = git("rev-parse", "HEAD")

            (repo_dir / "lib.rs").write_text("pub fn target(_x: i32) {}\n")
            git("add", ".")
            git("commit", "-m", "breaking")
            commit_sha = git("rev-parse", "HEAD")

            fake_bin = root / "fake-devmap"
            fake_bin.write_text("#!/bin/sh\nexit 0\n")
            fake_bin.chmod(0o755)
            fake_rg_bin = root / "fake-rg"
            fake_rg_bin.write_text("#!/bin/sh\nexit 0\n")
            fake_rg_bin.chmod(0o755)
            fake_lsp_bin = root / "fake-lsp"
            fake_lsp_bin.write_text("#!/bin/sh\nexit 0\n")
            fake_lsp_bin.chmod(0o755)

            corpus_path = root / "corpus.json"
            corpus_path.write_text(
                json.dumps(
                    {
                        "repositories": [
                            {
                                "name": "sample-repo",
                                "repo": "ext/sample-repo",
                                "language": "rust",
                                "pinned_commit": commit_sha,
                                "extensions": [".rs"],
                                "lsp_server": "rust-analyzer",
                            }
                        ]
                    }
                )
            )
            cases_dir = root / "cases"
            cases_dir.mkdir()
            (cases_dir / "blast_cases.json").write_text(
                json.dumps(
                    [
                        {
                            "case_id": "sample-1",
                            "repo": "sample-repo",
                            "commit": commit_sha,
                            "parent_commit": parent_sha,
                            "symbol": "target",
                            "def_file": "lib.rs",
                            "def_line": 1,
                            "def_col": 8,
                            "ground_truth_caller_files": ["caller.rs"],
                        }
                    ]
                )
            )
            (cases_dir / "suspects_cases.json").write_text(
                json.dumps(
                    [
                        {
                            "case_id": "susp-1",
                            "repo": "sample-repo",
                            "until_commit": commit_sha,
                            "since_commit": parent_sha,
                            "culprit_commit": commit_sha,
                            "symptom_symbol": "target",
                            "symptom_file": "lib.rs",
                        }
                    ]
                )
            )
            out_dir = root / "out"

            impact_walls = iter([0.10, 0.20, 0.40, 0.12, 0.22, 0.42, 0.11, 0.21, 0.41])
            blast_at_walls = iter([0.05, 0.15, 0.25])
            blast_walls = iter([0.08, 0.18, 0.38])
            rg_walls = iter([0.01, 0.02, 0.04])
            lsp_walls = iter([0.30, 0.50, 0.90])
            susp_walls = iter([0.12, 0.22, 0.52])
            blame_walls = iter([0.03, 0.06, 0.09])

            def fake_impact(*_args, **_kwargs):
                return {
                    "query": "lib.rs::target",
                    "files": ["caller.rs"],
                    "namesake_files": [],
                    "files_with_namesakes": ["caller.rs"],
                    "namesake_sites_count": 0,
                    "namesake_classifications": {},
                    "namesake_sample_sites": [],
                    "items": 1,
                    "walk_incomplete": False,
                    "walk_incomplete_reason": None,
                    "unavailable": False,
                    "truncated": False,
                    "wall_s": next(impact_walls),
                }

            def fake_blast_at(*_args, **_kwargs):
                return {
                    "files": ["caller.rs"],
                    "seeded_caller_files": [],
                    "complete": True,
                    "walk_incomplete": False,
                    "seeds_capped": False,
                    "change_unattributed": False,
                    "unavailable": [],
                    "walk_caveats": [],
                    "seeds": 1,
                    "wall_s": next(blast_at_walls),
                }

            def fake_blast(*_args, **_kwargs):
                return {
                    "files": ["caller.rs"],
                    "seeded_caller_files": [],
                    "complete": True,
                    "walk_incomplete": False,
                    "seeds_capped": False,
                    "change_unattributed": False,
                    "unavailable": [],
                    "walk_caveats": [],
                    "seeds": 1,
                    "wall_s": next(blast_walls),
                }

            def fake_rg(*_args, **_kwargs):
                return {"files": ["caller.rs"], "wall_s": next(rg_walls)}

            def fake_lsp(*_args, **_kwargs):
                return {"ok": True, "error": None, "files": ["caller.rs"], "wall_s": next(lsp_walls)}

            def fake_susp(*_args, **_kwargs):
                return {
                    "query": "lib.rs::target",
                    "ranked_commits": [commit_sha],
                    "complete": True,
                    "refused": False,
                    "waylode_available": True,
                    "waylode_walk_incomplete": False,
                    "unavailable": [],
                    "cone_size": 1,
                    "blamed_symbols": 1,
                    "wall_s": next(susp_walls),
                }

            def fake_blame(*_args, **_kwargs):
                return {
                    "ranked_commits": [commit_sha],
                    "refused": False,
                    "complete": True,
                    "wall_s": next(blame_walls),
                }

            with (
                mock.patch.object(ra.shutil, "which", return_value=str(fake_rg_bin)),
                mock.patch.object(ra, "resolve_lsp_binary", return_value=str(fake_lsp_bin)),
                mock.patch.object(ra, "run_devmap_impact", side_effect=fake_impact),
                mock.patch.object(ra, "run_devmap_blast_at", side_effect=fake_blast_at),
                mock.patch.object(ra, "run_devmap_blast", side_effect=fake_blast),
                mock.patch.object(ra, "run_rg_baseline", side_effect=fake_rg),
                mock.patch.object(ra, "query_lsp_references", side_effect=fake_lsp),
                mock.patch.object(ra, "run_devmap_suspects", side_effect=fake_susp),
                mock.patch.object(ra, "run_git_blame_recency", side_effect=fake_blame),
            ):
                rc = ra.main(
                    [
                        "--corpus",
                        str(corpus_path),
                        "--repos-dir",
                        str(repos_dir),
                        "--devmap",
                        str(fake_bin),
                        "--cases-dir",
                        str(cases_dir),
                        "--out",
                        str(out_dir),
                        "--repeats",
                        "3",
                    ]
                )

            self.assertEqual(rc, 0)
            summary = json.loads((out_dir / "summary.json").read_text())
            self.assertEqual(summary["provenance"]["repeats"], 3)

            imp_arm = summary["blast_radius"]["overall"]["devmap_impact"]
            self.assertAlmostEqual(imp_arm["min_wall_s"], 0.1)
            self.assertAlmostEqual(imp_arm["median_wall_s"], 0.2)
            self.assertAlmostEqual(imp_arm["max_wall_s"], 0.4)
            self.assertAlmostEqual(imp_arm["iqr_wall_s"], 0.15)
            self.assertEqual(set(imp_arm["spread"]["wall_s"].keys()), {"min", "median", "max", "p90"})
            self.assertAlmostEqual(imp_arm["spread"]["wall_s"]["min"], 0.1)
            self.assertAlmostEqual(imp_arm["spread"]["wall_s"]["median"], 0.2)
            self.assertAlmostEqual(imp_arm["spread"]["wall_s"]["max"], 0.4)

            susp_arm = summary["regression_suspects"]["overall"]["devmap_suspects"]
            self.assertAlmostEqual(susp_arm["min_wall_s"], 0.12)
            self.assertAlmostEqual(susp_arm["median_wall_s"], 0.22)
            self.assertAlmostEqual(susp_arm["max_wall_s"], 0.52)
            self.assertAlmostEqual(susp_arm["iqr_wall_s"], 0.2)
            self.assertEqual(set(susp_arm["spread"]["wall_s"].keys()), {"min", "median", "max", "p90"})

            rows = [
                json.loads(line)
                for line in (out_dir / "measurements.jsonl").read_text().splitlines()
                if line.strip()
            ]
            blast_row = next(r for r in rows if r["suite"] == "blast_radius")
            self.assertEqual(len(blast_row["devmap_impact"]["wall_samples_s"]), 3)
            self.assertAlmostEqual(blast_row["devmap_impact"]["wall_min_s"], 0.1)
            self.assertAlmostEqual(blast_row["devmap_impact"]["wall_median_s"], 0.2)
            self.assertAlmostEqual(blast_row["devmap_impact"]["wall_max_s"], 0.4)
            self.assertAlmostEqual(blast_row["devmap_impact"]["wall_iqr_s"], 0.15)

            report = (out_dir / "REPORT.md").read_text()
            self.assertIn("--repeats 3", report)
            self.assertIn("Wall Spread (min / IQR / max)", report)

    def test_invalid_repeats_rejected(self) -> None:
        with self.assertRaises(SystemExit):
            ra.main(
                [
                    "--corpus",
                    "c.json",
                    "--repos-dir",
                    ".",
                    "--devmap",
                    "devmap",
                    "--cases-dir",
                    ".",
                    "--out",
                    "out",
                    "--repeats",
                    "0",
                ]
            )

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


    def test_missing_lsp_binary_exits_fail_closed(self) -> None:
        import tempfile
        from unittest import mock

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            fake_devmap = root / "fake-devmap"
            fake_devmap.write_text("#!/bin/sh\nexit 0\n")
            fake_devmap.chmod(0o755)
            fake_rg = root / "fake-rg"
            fake_rg.write_text("#!/bin/sh\nexit 0\n")
            fake_rg.chmod(0o755)

            corpus_path = root / "corpus.json"
            corpus_path.write_text(
                json.dumps(
                    {
                        "repositories": [
                            {
                                "name": "sample-repo",
                                "repo": "ext/sample-repo",
                                "language": "rust",
                                "pinned_commit": "0" * 40,
                                "extensions": [".rs"],
                                "lsp_server": "rust-analyzer",
                            }
                        ]
                    }
                )
            )
            cases_dir = root / "cases"
            cases_dir.mkdir()
            (cases_dir / "blast_cases.json").write_text("[]\n")
            (cases_dir / "suspects_cases.json").write_text("[]\n")
            out_dir = root / "out"

            with (
                mock.patch.object(ra.shutil, "which", return_value=str(fake_rg)),
                mock.patch.object(ra, "resolve_lsp_binary", return_value=None),
            ):
                with self.assertRaises(SystemExit) as ctx:
                    ra.main(
                        [
                            "--corpus",
                            str(corpus_path),
                            "--repos-dir",
                            str(root),
                            "--devmap",
                            str(fake_devmap),
                            "--cases-dir",
                            str(cases_dir),
                            "--out",
                            str(out_dir),
                        ]
                    )
            self.assertIn("LSP binary not found: rust-analyzer", str(ctx.exception))
            self.assertFalse(out_dir.exists())

    def test_peer_adapter_registry_covers_all_10_parity_peers(self) -> None:
        expected = {
            "codegraph",
            "codebase-memory-mcp",
            "graphify",
            "gitnexus",
            "gortex",
            "sourcegraph-scip",
            "github-codeql",
            "semgrep",
            "aider-repo-map",
            "serena",
        }
        self.assertEqual(set(ra.PEER_ADAPTER_REGISTRY.keys()), expected)
        self.assertEqual(ra.PEER_ADAPTER_ALIASES["cbm"], "codebase-memory-mcp")
        self.assertEqual(ra.PEER_ADAPTER_ALIASES["scip"], "sourcegraph-scip")
        self.assertEqual(ra.PEER_ADAPTER_ALIASES["codeql"], "github-codeql")
        self.assertEqual(ra.PEER_ADAPTER_ALIASES["aider"], "aider-repo-map")

    def test_parse_peer_adapters_rejects_unknown_duplicate_or_missing(self) -> None:
        import tempfile

        with tempfile.TemporaryDirectory() as td:
            fake_bin = Path(td) / "cg"
            fake_bin.write_text("#!/bin/sh\nexit 0\n")
            fake_bin.chmod(0o755)

            with self.assertRaises(SystemExit) as ctx_unknown:
                ra.parse_peer_adapters(["nonexistent-peer=/bin/true"])
            self.assertIn("unknown peer adapter", str(ctx_unknown.exception))

            with self.assertRaises(SystemExit) as ctx_dup:
                ra.parse_peer_adapters([f"codegraph={fake_bin}", f"codegraph={fake_bin}"])
            self.assertIn("duplicate peer adapter", str(ctx_dup.exception))

            with self.assertRaises(SystemExit) as ctx_missing:
                ra.parse_peer_adapters([f"codegraph={Path(td) / 'does-not-exist'}"])
            self.assertIn("not found", str(ctx_missing.exception))

    def test_peer_adapters_offline_execution_fixture_repo_and_summary(self) -> None:
        import subprocess
        import tempfile
        from unittest import mock

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repos_dir = root / "repos"
            repo_dir = repos_dir / "sample-repo"
            repo_dir.mkdir(parents=True)

            def git(*args: str) -> str:
                proc = subprocess.run(
                    ["git", "-C", str(repo_dir), *args],
                    check=True,
                    capture_output=True,
                    text=True,
                )
                return proc.stdout.strip()

            git("init")
            git("config", "user.email", "test@example.com")
            git("config", "user.name", "Test")
            (repo_dir / "lib.rs").write_text("pub fn target() {}\n")
            (repo_dir / "caller.rs").write_text("fn use_it() { target(); }\n")
            git("add", ".")
            git("commit", "-m", "parent")
            parent_sha = git("rev-parse", "HEAD")

            (repo_dir / "lib.rs").write_text("pub fn target(_x: i32) {}\n")
            git("add", ".")
            git("commit", "-m", "breaking")
            commit_sha = git("rev-parse", "HEAD")

            fake_devmap = root / "fake-devmap"
            fake_devmap.write_text("#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'devmap 0.2.5'; fi\nexit 0\n")
            fake_devmap.chmod(0o755)
            fake_rg = root / "fake-rg"
            fake_rg.write_text("#!/bin/sh\nexit 0\n")
            fake_rg.chmod(0o755)
            fake_lsp = root / "fake-lsp"
            fake_lsp.write_text("#!/bin/sh\nexit 0\n")
            fake_lsp.chmod(0o755)

            # Mock CodeGraph binary that verifies offline_env() vars and returns JSON callers
            fake_cg = root / "fake-codegraph"
            fake_cg.write_text(
                "#!/bin/sh\n"
                "if [ \"$1\" = \"--version\" ]; then echo '1.6.0'; exit 0; fi\n"
                "if [ \"$GOPROXY\" != \"off\" ] || [ \"$CARGO_NET_OFFLINE\" != \"true\" ] || [ \"$NO_PROXY\" != \"*\" ]; then\n"
                "  echo 'offline env missing' >&2; exit 2\n"
                "fi\n"
                "if [ \"$1\" = \"init\" ]; then exit 0; fi\n"
                "if [ \"$1\" = \"impact\" ]; then\n"
                "  echo '{\"affected\": [{\"filePath\": \"caller.rs\"}, {\"filePath\": \"lib.rs\"}]}'\n"
                "  exit 0\n"
                "fi\n"
                "exit 1\n"
            )
            fake_cg.chmod(0o755)

            # Stateful mock CBM binary: writes index to CBM_CACHE_DIR ONLY when --persistence true
            # and fails trace_call_path if no persisted index exists.
            fake_cbm = root / "fake-cbm"
            fake_cbm.write_text(
                "#!/usr/bin/env python3\n"
                "import json, os, pathlib, sys\n"
                "args = sys.argv[1:]\n"
                "if args == ['--version']:\n"
                "    print('0.10.8')\n"
                "    sys.exit(0)\n"
                "cache_dir = os.environ.get('CBM_CACHE_DIR')\n"
                "if not cache_dir or os.environ.get('NO_PROXY') != '*':\n"
                "    print('isolated offline env missing', file=sys.stderr)\n"
                "    sys.exit(2)\n"
                "if len(args) >= 2 and args[0] == 'cli' and args[1] == 'index_repository':\n"
                "    persist = args[args.index('--persistence') + 1] if '--persistence' in args else 'false'\n"
                "    proj = args[args.index('--name') + 1]\n"
                "    if persist == 'true':\n"
                "        p = pathlib.Path(cache_dir)\n"
                "        p.mkdir(parents=True, exist_ok=True)\n"
                "        (p / f'{proj}.json').write_text(json.dumps({'indexed': True}))\n"
                "    sys.exit(0)\n"
                "if len(args) >= 2 and args[0] == 'cli' and args[1] == 'trace_path':\n"
                "    proj = args[args.index('--project') + 1]\n"
                "    idx_file = pathlib.Path(cache_dir) / f'{proj}.json'\n"
                "    if not idx_file.is_file():\n"
                "        print('project not indexed (persistence was false)', file=sys.stderr)\n"
                "        sys.exit(3)\n"
                "    print(json.dumps({'callers': {'cols': ['name', 'hop'], 'groups': [{'file': 'caller.rs', 'rows': [['c', 1]]}]}}))\n"
                "    sys.exit(0)\n"
                "sys.exit(1)\n"
            )
            fake_cbm.chmod(0o755)

            corpus_path = root / "corpus.json"
            corpus_path.write_text(
                json.dumps(
                    {
                        "repositories": [
                            {
                                "name": "sample-repo",
                                "repo": "ext/sample-repo",
                                "language": "rust",
                                "pinned_commit": commit_sha,
                                "extensions": [".rs"],
                                "lsp_server": "rust-analyzer",
                            }
                        ]
                    }
                )
            )
            cases_dir = root / "cases"
            cases_dir.mkdir()
            (cases_dir / "blast_cases.json").write_text(
                json.dumps(
                    [
                        {
                            "case_id": "sample-1",
                            "repo": "sample-repo",
                            "commit": commit_sha,
                            "parent_commit": parent_sha,
                            "symbol": "target",
                            "def_file": "lib.rs",
                            "def_line": 1,
                            "def_col": 8,
                            "ground_truth_caller_files": ["caller.rs"],
                        }
                    ]
                )
            )
            (cases_dir / "suspects_cases.json").write_text("[]\n")
            out_dir = root / "out"

            with (
                mock.patch.object(ra.shutil, "which", return_value=str(fake_rg)),
                mock.patch.object(ra, "resolve_lsp_binary", return_value=str(fake_lsp)),
                mock.patch.object(
                    ra,
                    "run_devmap_impact",
                    return_value={
                        "query": "lib.rs::target",
                        "files": ["caller.rs"],
                        "namesake_files": [],
                        "files_with_namesakes": ["caller.rs"],
                        "namesake_sites_count": 0,
                        "namesake_classifications": {},
                        "namesake_sample_sites": [],
                        "items": 1,
                        "walk_incomplete": False,
                        "walk_incomplete_reason": None,
                        "unavailable": False,
                        "truncated": False,
                        "wall_s": 0.05,
                    },
                ),
                mock.patch.object(
                    ra,
                    "run_devmap_blast_at",
                    return_value={
                        "files": ["caller.rs"],
                        "seeded_caller_files": [],
                        "complete": True,
                        "walk_incomplete": False,
                        "seeds_capped": False,
                        "change_unattributed": False,
                        "unavailable": [],
                        "walk_caveats": [],
                        "seeds": 1,
                        "wall_s": 0.05,
                    },
                ),
                mock.patch.object(
                    ra,
                    "run_devmap_blast",
                    return_value={
                        "files": ["caller.rs"],
                        "seeded_caller_files": [],
                        "complete": True,
                        "walk_incomplete": False,
                        "seeds_capped": False,
                        "change_unattributed": False,
                        "unavailable": [],
                        "walk_caveats": [],
                        "seeds": 1,
                        "wall_s": 0.05,
                    },
                ),
                mock.patch.object(ra, "run_rg_baseline", return_value={"files": ["caller.rs"], "wall_s": 0.01}),
                mock.patch.object(
                    ra,
                    "query_lsp_references",
                    return_value={"ok": True, "error": None, "files": ["caller.rs"], "wall_s": 0.1},
                ),
            ):
                rc = ra.main(
                    [
                        "--corpus",
                        str(corpus_path),
                        "--repos-dir",
                        str(repos_dir),
                        "--devmap",
                        str(fake_devmap),
                        "--cases-dir",
                        str(cases_dir),
                        "--out",
                        str(out_dir),
                        "--repeats",
                        "2",
                        "--peer-adapters",
                        f"codegraph={fake_cg},cbm={fake_cbm}",
                    ]
                )

            self.assertEqual(rc, 0)
            summary = json.loads((out_dir / "summary.json").read_text())
            self.assertEqual(summary["provenance"]["peer_adapters"], ["codegraph", "codebase-memory-mcp"])
            self.assertIn("codegraph", summary["provenance"]["binaries"])
            self.assertIn("codebase-memory-mcp", summary["provenance"]["binaries"])
            self.assertEqual(summary["tools"]["codegraph"]["version"], "1.6.0")
            self.assertEqual(summary["tools"]["codebase-memory-mcp"]["version"], "0.10.8")
            self.assertRegex(summary["run_date"], r"^\d{4}-\d{2}-\d{2}$")

            cg_arm = summary["blast_radius"]["overall"]["peer_codegraph"]
            self.assertEqual(cg_arm["cases"], 1)
            self.assertAlmostEqual(cg_arm["micro_recall"], 1.0)
            self.assertAlmostEqual(cg_arm["micro_precision"], 1.0)
            self.assertAlmostEqual(cg_arm["ok_rate"], 1.0)

            cbm_arm = summary["blast_radius"]["overall"]["peer_codebase_memory_mcp"]
            self.assertEqual(cbm_arm["cases"], 1)
            self.assertAlmostEqual(cbm_arm["micro_recall"], 1.0)
            self.assertAlmostEqual(cbm_arm["ok_rate"], 1.0)

            report = (out_dir / "REPORT.md").read_text()
            self.assertIn("CodeGraph (`codegraph`)", report)
            self.assertIn("codebase-memory-mcp (`codebase-memory-mcp`)", report)
            self.assertIn("### Peer Adapter Blast-Radius Breakdown", report)

    def test_peer_adapter_binary_tamper_fails_sha256_postcheck(self) -> None:
        import subprocess
        import tempfile
        from unittest import mock

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repos_dir = root / "repos"
            repo_dir = repos_dir / "sample-repo"
            repo_dir.mkdir(parents=True)

            def git(*args: str) -> str:
                proc = subprocess.run(
                    ["git", "-C", str(repo_dir), *args],
                    check=True,
                    capture_output=True,
                    text=True,
                )
                return proc.stdout.strip()

            git("init")
            git("config", "user.email", "test@example.com")
            git("config", "user.name", "Test")
            (repo_dir / "lib.rs").write_text("pub fn target() {}\n")
            git("add", ".")
            git("commit", "-m", "init")
            sha = git("rev-parse", "HEAD")

            fake_devmap = root / "fake-devmap"
            fake_devmap.write_text("#!/bin/sh\nexit 0\n")
            fake_devmap.chmod(0o755)
            fake_rg = root / "fake-rg"
            fake_rg.write_text("#!/bin/sh\nexit 0\n")
            fake_rg.chmod(0o755)
            fake_lsp = root / "fake-lsp"
            fake_lsp.write_text("#!/bin/sh\nexit 0\n")
            fake_lsp.chmod(0o755)

            # Peer binary that self-mutates on query to trigger SHA-256 post-check failure
            tamper_cg = root / "tamper-codegraph"
            tamper_cg.write_text(
                "#!/bin/sh\n"
                "if [ \"$1\" = \"--version\" ]; then echo '1.6.0'; exit 0; fi\n"
                "if [ \"$1\" = \"init\" ]; then exit 0; fi\n"
                f"echo '# mutated' >> '{tamper_cg}'\n"
                "echo '[]'\n"
            )
            tamper_cg.chmod(0o755)

            corpus_path = root / "corpus.json"
            corpus_path.write_text(
                json.dumps(
                    {
                        "repositories": [
                            {
                                "name": "sample-repo",
                                "repo": "ext/sample-repo",
                                "language": "rust",
                                "pinned_commit": sha,
                                "extensions": [".rs"],
                                "lsp_server": "rust-analyzer",
                            }
                        ]
                    }
                )
            )
            cases_dir = root / "cases"
            cases_dir.mkdir()
            (cases_dir / "blast_cases.json").write_text(
                json.dumps(
                    [
                        {
                            "case_id": "sample-1",
                            "repo": "sample-repo",
                            "commit": sha,
                            "parent_commit": sha,
                            "symbol": "target",
                            "def_file": "lib.rs",
                            "def_line": 1,
                            "def_col": 8,
                            "ground_truth_caller_files": [],
                        }
                    ]
                )
            )
            (cases_dir / "suspects_cases.json").write_text("[]\n")

            with (
                mock.patch.object(ra.shutil, "which", return_value=str(fake_rg)),
                mock.patch.object(ra, "resolve_lsp_binary", return_value=str(fake_lsp)),
                mock.patch.object(
                    ra,
                    "run_devmap_impact",
                    return_value={
                        "query": "target",
                        "files": [],
                        "namesake_files": [],
                        "files_with_namesakes": [],
                        "namesake_sites_count": 0,
                        "namesake_classifications": {},
                        "namesake_sample_sites": [],
                        "items": 0,
                        "walk_incomplete": False,
                        "walk_incomplete_reason": None,
                        "unavailable": False,
                        "truncated": False,
                        "wall_s": 0.01,
                    },
                ),
                mock.patch.object(
                    ra,
                    "run_devmap_blast_at",
                    return_value={
                        "files": [],
                        "seeded_caller_files": [],
                        "complete": True,
                        "walk_incomplete": False,
                        "seeds_capped": False,
                        "change_unattributed": False,
                        "unavailable": [],
                        "walk_caveats": [],
                        "seeds": 1,
                        "wall_s": 0.01,
                    },
                ),
                mock.patch.object(
                    ra,
                    "run_devmap_blast",
                    return_value={
                        "files": [],
                        "seeded_caller_files": [],
                        "complete": True,
                        "walk_incomplete": False,
                        "seeds_capped": False,
                        "change_unattributed": False,
                        "unavailable": [],
                        "walk_caveats": [],
                        "seeds": 1,
                        "wall_s": 0.01,
                    },
                ),
                mock.patch.object(ra, "run_rg_baseline", return_value={"files": [], "wall_s": 0.01}),
                mock.patch.object(
                    ra,
                    "query_lsp_references",
                    return_value={"ok": True, "error": None, "files": [], "wall_s": 0.01},
                ),
            ):
                with self.assertRaises(SystemExit) as ctx:
                    ra.main(
                        [
                            "--corpus",
                            str(corpus_path),
                            "--repos-dir",
                            str(repos_dir),
                            "--devmap",
                            str(fake_devmap),
                            "--cases-dir",
                            str(cases_dir),
                            "--out",
                            str(root / "out"),
                            "--repeats",
                            "1",
                            "--peer-adapters",
                            f"codegraph={tamper_cg}",
                        ]
                    )
            self.assertIn("codegraph binary changed during benchmark", str(ctx.exception))

    def test_stateful_cbm_fails_without_persistence_and_passes_with_persistence(self) -> None:
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            wt = root / "wt"
            wt.mkdir()
            (wt / "caller.py").write_text("def c():\n    return target()\n")
            (wt / "lib.py").write_text("def target():\n    return 1\n")

            fake_cbm = root / "stateful-cbm"
            fake_cbm.write_text(
                "#!/usr/bin/env python3\n"
                "import json, os, pathlib, sys\n"
                "args = sys.argv[1:]\n"
                "cache = pathlib.Path(os.environ['CBM_CACHE_DIR'])\n"
                "if args[:2] == ['cli', 'index_repository']:\n"
                "    persist = args[args.index('--persistence') + 1]\n"
                "    proj = args[args.index('--name') + 1]\n"
                "    if persist == 'true':\n"
                "        cache.mkdir(parents=True, exist_ok=True)\n"
                "        (cache / f'{proj}.idx').write_text('ok')\n"
                "    sys.exit(0)\n"
                "if args[:2] == ['cli', 'trace_path']:\n"
                "    proj = args[args.index('--project') + 1]\n"
                "    if not (cache / f'{proj}.idx').is_file():\n"
                "        print('missing index', file=sys.stderr)\n"
                "        sys.exit(2)\n"
                "    print(json.dumps({'callers': {'cols': ['name', 'hop'], 'groups': [{'file': 'caller.py', 'rows': [['c', 1]]}]}}))\n"
                "    sys.exit(0)\n"
                "sys.exit(1)\n"
            )
            fake_cbm.chmod(0o755)

            adapter = ra.PEER_ADAPTER_REGISTRY["codebase-memory-mcp"]
            # With --persistence false, separate query subprocess MUST fail.
            st_false = root / "st-false"
            st_false.mkdir()
            b_false = adapter.build_cmd(fake_cbm, wt, st_false, "proj-f", cbm_persistence=False)
            self.assertEqual(b_false[b_false.index("--persistence") + 1], "false")
            ra.run_cmd(b_false, cwd=wt, extra_env=adapter.env_overrides(st_false))
            res_false = ra.run_peer_blast_adapter(adapter, fake_cbm, wt, st_false, "proj-f", "target", "lib.py")
            self.assertFalse(res_false["ok"])

            # Default (--persistence true) persists into isolated CBM_CACHE_DIR and passes.
            st_true = root / "st-true"
            st_true.mkdir()
            b_true = adapter.build_cmd(fake_cbm, wt, st_true, "proj-t")
            self.assertEqual(b_true[b_true.index("--persistence") + 1], "true")
            ra.run_cmd(b_true, cwd=wt, extra_env=adapter.env_overrides(st_true))
            res_true = ra.run_peer_blast_adapter(adapter, fake_cbm, wt, st_true, "proj-t", "target", "lib.py")
            self.assertTrue(res_true["ok"])
            self.assertEqual(res_true["files"], ["caller.py"])

    def test_code_intelligence_peers_use_valid_upstream_protocols(self) -> None:
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            wt = root / "wt"
            wt.mkdir()
            (wt / "caller.py").write_text("def c():\n    return target()\n")
            (wt / "lib.py").write_text("def target():\n    return 1\n")

            # 1. Aider marks callers unsupported instead of invoking fabricated flags.
            aider = ra.PEER_ADAPTER_REGISTRY["aider-repo-map"]
            self.assertIsNone(aider.query_cmd(Path("/bin/aider"), wt, root / "st-a", "p", "target", "lib.py"))
            aider_res = ra.run_peer_blast_adapter(aider, Path("/bin/aider"), wt, root / "st-a", "p", "target", "lib.py")
            self.assertFalse(aider_res["ok"])
            self.assertIs(aider_res.get("supported"), False)

            # 2. Semgrep scans with a rule scoped to one language.
            fake_semgrep = root / "fake-semgrep"
            fake_semgrep.write_text(
                "#!/usr/bin/env python3\n"
                "import json, sys\n"
                "args = sys.argv[1:]\n"
                "rule = json.load(open(args[args.index('--config') + 1]))['rules'][0]\n"
                "if rule['languages'] != ['python']:\n"
                "    sys.exit(2)\n"
                "print(json.dumps({'results': [{'path': 'caller.py'}], 'errors': []}))\n"
            )
            fake_semgrep.chmod(0o755)
            sg = ra.PEER_ADAPTER_REGISTRY["semgrep"]
            sg_res = ra.run_peer_blast_adapter(sg, fake_semgrep, wt, root / "st-sg", "p", "target", "lib.py", language="python")
            self.assertTrue(sg_res["ok"])
            self.assertEqual(sg_res["files"], ["caller.py"])

            # 3. CodeQL uses --language, checked-in .ql query file, and bqrs decode.
            fake_codeql = root / "fake-codeql"
            fake_codeql.write_text(
                "#!/usr/bin/env python3\n"
                "import json, pathlib, sys\n"
                "args = sys.argv[1:]\n"
                "if args[:2] == ['database', 'create']:\n"
                "    assert any(a.startswith('--language=') for a in args), args\n"
                "    pathlib.Path(args[2]).mkdir(parents=True, exist_ok=True)\n"
                "    sys.exit(0)\n"
                "if args[:2] == ['query', 'run']:\n"
                "    assert '--symbol' not in args and '--callers' not in args, args\n"
                "    ql = pathlib.Path(args[-1])\n"
                "    assert ql.suffix == '.ql' and ql.is_file(), args\n"
                "    out_arg = [a for a in args if a.startswith('--output=')][0]\n"
                "    pathlib.Path(out_arg.split('=', 1)[1]).write_text('bqrs-stub')\n"
                "    sys.exit(0)\n"
                "if args[:2] == ['bqrs', 'decode']:\n"
                "    assert '--format=json' in args, args\n"
                "    print(json.dumps({'#select': {'tuples': [['caller.py', 'c', 'target']]}}))\n"
                "    sys.exit(0)\n"
                "sys.exit(2)\n"
            )
            fake_codeql.chmod(0o755)
            cql = ra.PEER_ADAPTER_REGISTRY["github-codeql"]
            st_cql = root / "st-cql"
            st_cql.mkdir()
            cql_build = cql.build_cmd(fake_codeql, wt, st_cql, "p", language="python")
            bp = ra.run_cmd(cql_build, cwd=wt, extra_env=cql.env_overrides(st_cql))
            self.assertEqual(bp.returncode, 0, bp.stderr)
            cql_res = ra.run_peer_blast_adapter(cql, fake_codeql, wt, st_cql, "p", "target", "lib.py", language="python")
            self.assertTrue(cql_res["ok"], cql_res)
            self.assertEqual(cql_res["files"], ["caller.py"])

            # 4. Serena uses `serena project index` + stdio MCP `start-mcp-server`.
            fake_serena = root / "fake-serena"
            fake_serena.write_text(
                "#!/usr/bin/env python3\n"
                "import json, sys\n"
                "args = sys.argv[1:]\n"
                "if args[:2] == ['project', 'index']:\n"
                "    sys.exit(0)\n"
                "if args and args[0] == 'start-mcp-server':\n"
                "    for line in sys.stdin:\n"
                "        req = json.loads(line)\n"
                "        if 'id' not in req: continue\n"
                "        m = req['method']\n"
                "        if m == 'initialize': res = {'protocolVersion': '2025-11-25', 'capabilities': {}}\n"
                "        elif m == 'tools/list': res = {'tools': [{'name': 'find_symbol'}, {'name': 'find_referencing_symbols'}]}\n"
                "        elif m == 'tools/call':\n"
                "            res = {'structuredContent': {'references': [{'relative_path': 'caller.py', 'caller_symbol': 'c'}]}}\n"
                "        else: res = {}\n"
                "        print(json.dumps({'jsonrpc': '2.0', 'id': req['id'], 'result': res}), flush=True)\n"
                "    sys.exit(0)\n"
                "sys.exit(2)\n"
            )
            fake_serena.chmod(0o755)
            ser = ra.PEER_ADAPTER_REGISTRY["serena"]
            st_ser = root / "st-ser"
            st_ser.mkdir()
            ser_build = ser.build_cmd(fake_serena, wt, st_ser, "p", language="python")
            self.assertEqual(ser_build[:3], [str(fake_serena), "project", "index"])
            self.assertEqual(ra.run_cmd(ser_build, cwd=wt, extra_env=ser.env_overrides(st_ser)).returncode, 0)
            ser_res = ra.run_peer_blast_adapter(ser, fake_serena, wt, st_ser, "p", "target", "lib.py", language="python")
            self.assertTrue(ser_res["ok"], ser_res)
            self.assertEqual(ser_res["files"], ["caller.py"])

    def test_check_adapters_cli_passes_valid_and_fails_drifted_binary(self) -> None:
        import io
        import tempfile
        from contextlib import redirect_stdout

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            good_semgrep = root / "good-semgrep"
            good_semgrep.write_text(
                "#!/usr/bin/env python3\n"
                "import sys\n"
                "args = sys.argv[1:]\n"
                "if args == ['--version']: print('1.99.0')\n"
                "elif args == ['--help']: print('Commands: scan')\n"
                "elif args == ['scan', '--help']: print('--json --metrics --lang --pattern')\n"
                "else: sys.exit(1)\n"
            )
            good_semgrep.chmod(0o755)

            bad_semgrep = root / "bad-semgrep"
            bad_semgrep.write_text(
                "#!/usr/bin/env python3\n"
                "import sys\n"
                "args = sys.argv[1:]\n"
                "if args == ['--version']: print('1.99.0')\n"
                "elif args == ['--help']: print('Commands: scan')\n"
                "elif args == ['scan', '--help']: print('--json --metrics --pattern')\n"
                "else: sys.exit(1)\n"
            )
            bad_semgrep.chmod(0o755)

            buf_ok = io.StringIO()
            with redirect_stdout(buf_ok):
                rc_ok = ra.main(["--check-adapters", "--peer-adapters", f"semgrep={good_semgrep}"])
            self.assertEqual(rc_ok, 0)
            self.assertTrue(json.loads(buf_ok.getvalue())["ok"])

            buf_bad = io.StringIO()
            with redirect_stdout(buf_bad):
                rc_bad = ra.main(["--check-adapters", "--peer-adapters", f"semgrep={bad_semgrep}"])
            self.assertEqual(rc_bad, 1)
            report = json.loads(buf_bad.getvalue())
            self.assertFalse(report["ok"])
            self.assertIn("--lang", " ".join(report["adapters"][0]["errors"]))

    def test_run_repeated_retains_per_repeat_results_and_computes_accuracy_spread(self) -> None:
        calls = iter([
            {"files": ["a.rs"], "wall_s": 0.10},
            {"files": ["a.rs", "b.rs"], "wall_s": 0.20},
            {"files": ["a.rs", "c.rs"], "wall_s": 0.30},
        ])
        rep = ra.run_repeated(lambda: next(calls), repeats=3)
        self.assertEqual(len(rep["repeat_results"]), 3)
        self.assertEqual([r["files"] for r in rep["repeat_results"]], [["a.rs"], ["a.rs", "b.rs"], ["a.rs", "c.rs"]])

        gt = {"a.rs", "b.rs"}
        repeat_metrics = [
            {**ra.compute_prf(set(r["files"]), gt), "wall_s": r["wall_s"]}
            for r in rep["repeat_results"]
        ]
        # Repeat 0: tp=1,fp=0,fn=1 -> P=1.0, R=0.5
        # Repeat 1: tp=2,fp=0,fn=0 -> P=1.0, R=1.0
        # Repeat 2: tp=1,fp=1,fn=1 -> P=0.5, R=0.5
        blast_rows = [
            {
                "repo": "r1",
                "devmap_impact": {
                    **ra.compute_prf(set(rep["files"]), gt),
                    "wall_s": rep["wall_s"],
                    "wall_samples_s": rep["wall_samples_s"],
                    "repeat_metrics": repeat_metrics,
                    "walk_incomplete": False,
                    "unavailable": False,
                    "truncated": False,
                },
            }
        ]
        agg = ra.aggregate_blast_arm(blast_rows, "devmap_impact")
        sp = agg["spread"]
        for key in ("micro_precision", "micro_recall", "macro_precision", "macro_recall", "wall_s"):
            self.assertIn(key, sp)
            self.assertIsNotNone(sp[key]["min"])
            self.assertIsNotNone(sp[key]["median"])
            self.assertIsNotNone(sp[key]["max"])
            self.assertIsNotNone(sp[key]["p90"])
        self.assertAlmostEqual(sp["micro_precision"]["min"], 0.5, places=4)
        self.assertAlmostEqual(sp["micro_precision"]["median"], 1.0, places=4)
        self.assertAlmostEqual(sp["micro_precision"]["max"], 1.0, places=4)
        self.assertAlmostEqual(sp["micro_recall"]["min"], 0.5, places=4)
        self.assertAlmostEqual(sp["micro_recall"]["median"], 0.5, places=4)
        self.assertAlmostEqual(sp["micro_recall"]["max"], 1.0, places=4)

        susp_rows = [
            {
                "repo": "r1",
                "devmap_suspects": {
                    "hit_at_1": 1,
                    "hit_at_5": 1,
                    "rr": 1.0,
                    "refused": False,
                    "complete": True,
                    "wall_s": 0.2,
                    "wall_samples_s": [0.1, 0.2, 0.3],
                    "repeat_metrics": [
                        {"hit_at_1": 0, "hit_at_5": 0, "rr": 0.0, "wall_s": 0.1},
                        {"hit_at_1": 1, "hit_at_5": 1, "rr": 1.0, "wall_s": 0.2},
                        {"hit_at_1": 1, "hit_at_5": 1, "rr": 1.0, "wall_s": 0.3},
                    ],
                },
            }
        ]
        s_agg = ra.aggregate_suspects_arm(susp_rows, "devmap_suspects")
        self.assertAlmostEqual(s_agg["spread"]["hit_at_5"]["min"], 0.0, places=4)
        self.assertAlmostEqual(s_agg["spread"]["hit_at_5"]["median"], 1.0, places=4)
        self.assertAlmostEqual(s_agg["spread"]["hit_at_5"]["max"], 1.0, places=4)

    def test_render_report_includes_overall_and_per_repo_precision_recall_hit5_spread_tables(self) -> None:
        sp_blast = {
            "wall_s": {"min": 0.05, "median": 0.10, "max": 0.15, "p90": 0.14},
            "micro_precision": {"min": 0.70, "median": 0.75, "max": 0.80, "p90": 0.79},
            "micro_recall": {"min": 0.80, "median": 0.85, "max": 0.90, "p90": 0.89},
            "macro_precision": {"min": 0.65, "median": 0.70, "max": 0.75, "p90": 0.74},
            "macro_recall": {"min": 0.82, "median": 0.86, "max": 0.92, "p90": 0.91},
        }
        sp_susp = {
            "wall_s": {"min": 0.10, "median": 0.12, "max": 0.18, "p90": 0.17},
            "hit_at_5": {"min": 0.60, "median": 0.80, "max": 1.00, "p90": 0.96},
        }
        arm_blast = {
            "cases": 2,
            "tp": 4,
            "fp": 1,
            "fn": 1,
            "micro_precision": 0.80,
            "micro_recall": 0.80,
            "micro_f1": 0.80,
            "macro_precision": 0.75,
            "macro_recall": 0.85,
            "macro_f1": 0.80,
            "min_wall_s": 0.05,
            "median_wall_s": 0.10,
            "max_wall_s": 0.15,
            "iqr_wall_s": 0.05,
            "walk_incomplete_count": 0,
            "walk_incomplete_rate": 0.0,
            "complete_false_count": 0,
            "complete_false_rate": 0.0,
            "seeds_capped_count": 0,
            "seeds_capped_rate": 0.0,
            "change_unattributed_count": 0,
            "change_unattributed_rate": 0.0,
            "lsp_ok_rate": 1.0,
            "spread": sp_blast,
        }
        arm_susp = {
            "cases": 2,
            "hit_at_1": 0.50,
            "hit_at_1_count": 1,
            "hit_at_5": 0.80,
            "hit_at_5_count": 2,
            "mrr": 0.75,
            "refusal_count": 0,
            "refusal_rate": 0.0,
            "incomplete_count": 0,
            "incomplete_rate": 0.0,
            "min_wall_s": 0.10,
            "median_wall_s": 0.12,
            "max_wall_s": 0.18,
            "iqr_wall_s": 0.04,
            "spread": sp_susp,
        }
        repo_meta = {
            "name": "lz4",
            "repo": "lz4/lz4",
            "language": "c",
            "pinned_commit": "abc123",
            "lsp_server": "clangd",
        }
        summary = {
            "run_id": "20261221-multirepo",
            "provenance": {
                "timestamp_utc": "2026-12-21T12:00:00Z",
                "repeats": 3,
                "load_1m_range": [0.1, 0.5],
                "excluded_owner_repos": ["devcouncil"],
                "repositories": [repo_meta],
                "binaries": {"devmap": {"path": "/tmp/devmap", "sha256": "deadbeef"}},
            },
            "blast_radius": {
                "cases": 2,
                "overall": {
                    "devmap_impact": arm_blast,
                    "devmap_blast": arm_blast,
                    "rg": arm_blast,
                    "lsp": arm_blast,
                },
                "by_repo": {
                    "lz4": {
                        "devmap_impact": arm_blast,
                        "devmap_blast": arm_blast,
                        "rg": arm_blast,
                        "lsp": arm_blast,
                    }
                },
            },
            "regression_suspects": {
                "cases": 2,
                "overall": {"devmap_suspects": arm_susp, "git_blame_recency": arm_susp},
                "by_repo": {"lz4": {"devmap_suspects": arm_susp, "git_blame_recency": arm_susp}},
            },
            "verdicts": {
                "blast_radius": {"verdict": "PASSED", "reasons": []},
                "regression_suspects": {"verdict": "PASSED", "reasons": []},
            },
        }
        report = ra.render_report(summary)
        self.assertIn("### Repeat Spread (min / median / max / p90)", report)
        self.assertIn("| `devmap impact` Micro Precision | 70.0% | 75.0% | 80.0% | 79.0% |", report)
        self.assertIn("| `devmap impact` Micro Recall | 80.0% | 85.0% | 90.0% | 89.0% |", report)
        self.assertIn("| `devmap impact` Macro Precision | 65.0% | 70.0% | 75.0% | 74.0% |", report)
        self.assertIn("| `devmap impact` Macro Recall | 82.0% | 86.0% | 92.0% | 91.0% |", report)
        self.assertIn("| `devmap suspects` Hit@5 | 60.0% | 80.0% | 100.0% | 96.0% |", report)
        self.assertIn("### Per-Repository Repeat Spread (min / median / max / p90)", report)
        self.assertIn("| `lz4/lz4` (c) | 70.0% / 75.0% / 80.0% / 79.0% |", report)

    def test_check_freshness_enforces_age_repeats_coverage_and_spread(self) -> None:
        from datetime import date
        import tempfile
        import check_freshness as cf

        def _make_spread_blast() -> dict:
            return {
                "wall_s": {"min": 0.1, "median": 0.2, "max": 0.3, "p90": 0.28},
                "micro_precision": {"min": 0.5, "median": 0.5, "max": 0.5, "p90": 0.5},
                "micro_recall": {"min": 0.6, "median": 0.6, "max": 0.6, "p90": 0.6},
                "macro_precision": {"min": 0.5, "median": 0.5, "max": 0.5, "p90": 0.5},
                "macro_recall": {"min": 0.6, "median": 0.6, "max": 0.6, "p90": 0.6},
            }

        def _make_spread_susp() -> dict:
            return {
                "wall_s": {"min": 0.1, "median": 0.2, "max": 0.3, "p90": 0.28},
                "hit_at_5": {"min": 0.7, "median": 0.7, "max": 0.7, "p90": 0.7},
            }

        def _write_fixture(root: Path, *, run_date: str = "2026-12-21", repeats: int = 3, repos: list[str] | None = None, null_spread: bool = False) -> tuple[Path, Path]:
            repos = repos if repos is not None else ["lz4", "gson"]
            root.mkdir(parents=True, exist_ok=True)
            corpus_path = root / "corpus.json"
            corpus_path.write_text(json.dumps({"repositories": [{"name": "lz4"}, {"name": "gson"}]}))
            results_dir = root / "results"
            run_dir = results_dir / f"{run_date.replace('-', '')}-multirepo"
            run_dir.mkdir(parents=True, exist_ok=True)
            overall_b = _make_spread_blast()
            if null_spread:
                overall_b["micro_recall"] = {"min": None, "median": None, "max": None, "p90": None}
            summary = {
                "run_id": run_dir.name,
                "run_date": run_date,
                "provenance": {
                    "timestamp_utc": f"{run_date}T00:00:00Z",
                    "repeats": repeats,
                    "repositories": [{"name": r} for r in repos],
                },
                "blast_radius": {
                    "overall": {"devmap_impact": {"cases": len(repos), "spread": overall_b}},
                    "by_repo": {r: {"devmap_impact": {"cases": 1, "spread": _make_spread_blast()}} for r in repos},
                },
                "regression_suspects": {
                    "overall": {"devmap_suspects": {"cases": len(repos), "spread": _make_spread_susp()}},
                    "by_repo": {r: {"devmap_suspects": {"cases": 1, "spread": _make_spread_susp()}} for r in repos},
                },
            }
            (run_dir / "summary.json").write_text(json.dumps(summary))
            return results_dir, corpus_path

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            # 1. Valid fresh 3-repeat run passes
            res_ok, corp_ok = _write_fixture(root / "ok")
            ok, errs, _ = cf.validate_accuracy_freshness(res_ok, corp_ok, as_of_date=date(2026, 12, 21))
            self.assertTrue(ok, errs)

            # 2. Stale (>90 days) fails
            ok_stale, errs_stale, _ = cf.validate_accuracy_freshness(res_ok, corp_ok, as_of_date=date(2027, 4, 15))
            self.assertFalse(ok_stale)
            self.assertTrue(any("stale" in e for e in errs_stale), errs_stale)

            # 3. Repeats < 3 fails
            res_rep, corp_rep = _write_fixture(root / "rep", repeats=1)
            ok_rep, errs_rep, _ = cf.validate_accuracy_freshness(res_rep, corp_rep, as_of_date=date(2026, 12, 21))
            self.assertFalse(ok_rep)
            self.assertTrue(any("repeats" in e for e in errs_rep), errs_rep)

            # 4. Missing corpus repo fails
            res_cov, corp_cov = _write_fixture(root / "cov", repos=["lz4"])
            ok_cov, errs_cov, _ = cf.validate_accuracy_freshness(res_cov, corp_cov, as_of_date=date(2026, 12, 21))
            self.assertFalse(ok_cov)
            self.assertTrue(any("gson" in e for e in errs_cov), errs_cov)

            # 5. Null spread field fails
            res_null, corp_null = _write_fixture(root / "null", null_spread=True)
            ok_null, errs_null, _ = cf.validate_accuracy_freshness(res_null, corp_null, as_of_date=date(2026, 12, 21))
            self.assertFalse(ok_null)
            self.assertTrue(any("micro_recall" in e for e in errs_null), errs_null)

    def _ask_fake_peer(self, name: str, script: str, files: dict[str, str], def_file: str) -> dict:
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            wt = Path(tmp) / "wt"
            for path, body in files.items():
                (wt / path).parent.mkdir(parents=True, exist_ok=True)
                (wt / path).write_text(body)
            ra.run_cmd(["git", "init", "-q"], cwd=wt)
            ra.run_cmd(["git", "add", "-A"], cwd=wt)
            binary = Path(tmp) / "peer"
            binary.write_text("#!/usr/bin/env python3\nimport json, sys\na = sys.argv[1:]\n" + script)
            binary.chmod(0o755)
            return ra.run_peer_blast_adapter(
                ra.PEER_ADAPTER_REGISTRY[name], binary, wt, Path(tmp) / "st", "proj", "f", def_file)

    def test_ambiguous_peer_is_asked_about_every_definition_in_the_file(self) -> None:
        files = {"a.py": "", "b.py": "", "x.py": "", "y.py": ""}
        ids = {"A.f": "x.py", "B.f": "y.py", "other": "b.py"}
        cases = {
            "gortex": f"""
ids = {{"r/a.py::" + k: v for k, v in {ids!r}.items()}}
if a[1] == "dependents":
    print(json.dumps({{"nodes": [], "edges": [{{"from": ids[a[2]] + "::c"}}]}}))
else:
    print(json.dumps({{"results": [
        {{"file_path": "r/" + ("b.py" if i.endswith("other") else "a.py"), "id": i, "repo_prefix": "r",
          "name": "f", "kind": "method"}} for i in ids]}}))
""",
            "gitnexus": f"""
ids = {{"Method:a.py:" + k: v for k, v in {ids!r}.items()}}
if "--uid" in a:
    print(json.dumps({{"byDepth": {{"1": [{{"filePath": ids[a[a.index("--uid") + 1]]}}]}}}}))
else:
    print(json.dumps({{"status": "ambiguous", "candidates": [
        {{"filePath": "b.py" if i.endswith("other") else "a.py", "uid": i}} for i in ids]}}))
""",
            "codebase-memory-mcp": f"""
ids = {ids!r}
name = a[a.index("--function-name") + 1]
if name in ids:
    print(json.dumps({{"callers": {{"cols": ["name"], "groups": [{{"file": ids[name], "rows": [["c"]]}}]}}}}))
else:
    print(json.dumps({{"status": "ambiguous", "suggestions": [
        {{"file_path": "b.py" if i == "other" else "a.py", "qualified_name": i}} for i in ids]}}))
""",
            "graphify": f"""
ids = {ids!r}
if a[1] in ids:
    print("Affected nodes for f\\nRelations: calls\\nDepth: 3\\n- .c() [calls] " + ids[a[1]] + ":L3,L9")
else:
    print("Ambiguous: 'f' matches 3 nodes in different files.\\n" + "\\n".join(
        ("  b.py" if i == "other" else "  a.py") + "\\n    id: " + i for i in ids), file=sys.stderr)
    sys.exit(3)
""",
        }
        for name, script in cases.items():
            with self.subTest(name):
                res = self._ask_fake_peer(name, script, files, "a.py")
                self.assertTrue(res["ok"], res["error"])
                self.assertEqual(res["files"], ["x.py", "y.py"])
                self.assertEqual(res["questions"], 3)

    def test_peer_without_the_name_in_that_file_is_asked_for_the_bare_name(self) -> None:
        script = """
if "--file" in a:
    print(json.dumps({"error": "not found"}))
    sys.exit(1)
print(json.dumps({"byDepth": {"1": [{"filePath": "x.c"}]}}))
"""
        res = self._ask_fake_peer("gitnexus", script, {"a.h": "", "x.c": ""}, "a.h")
        self.assertEqual((res["ok"], res["files"]), (True, ["x.c"]))

    def test_a_long_answer_survives_a_peer_that_exits_before_a_pipe_drains(self) -> None:
        # What node does on process.exit(): whatever a pipe has not taken is lost.
        script = "import os\nos.set_blocking(1, False)\nos.write(1, b'x' * 300000)\nos._exit(0)\n"
        proc = ra.run_cmd([sys.executable, "-c", script])
        self.assertEqual(len(proc.stdout), 300000)

    def test_impact_questions_are_not_limited_to_calls(self) -> None:
        wt, st = Path("/tmp/wt"), Path("/tmp/st")

        def argv(peer: str, symbol: str = "f") -> list[str]:
            cmd = ra.PEER_ADAPTER_REGISTRY[peer].query_cmd(Path("/bin/peer"), wt, st, "proj", symbol, "a.py")
            assert cmd is not None
            return cmd

        self.assertNotIn("--relation", argv("graphify"))
        self.assertIn("USAGE", argv("codebase-memory-mcp")[argv("codebase-memory-mcp").index("--edge-types") + 1])
        self.assertIn("dependents", argv("gortex", "r/a.py::A.f"))

    def test_cbm_file_node_is_that_file(self) -> None:
        script = """
print(json.dumps({"callers": {"cols": ["name"], "groups": [{"qn_prefix": "proj.app.main.py", "rows": [["__file__"]]}]}}))
"""
        res = self._ask_fake_peer("codebase-memory-mcp", script, {"a.py": "", "app/main.py": ""}, "a.py")
        self.assertEqual((res["ok"], res["files"]), (True, ["app/main.py"]))

    def test_devmap_is_also_asked_without_its_default_answer_limit(self) -> None:
        from unittest import mock

        answer = mock.Mock(returncode=0, stdout='{"resolution": "Available", "items": []}')
        with mock.patch.object(ra, "run_cmd", return_value=answer) as run:
            ra.run_devmap_impact(Path("devmap"), Path("db"), Path("wt"), "f", "a.py", budget=ra.IMPACT_BUDGET_ALL)
            ra.run_devmap_impact(Path("devmap"), Path("db"), Path("wt"), "f", "a.py")
        self.assertIn("--budget", run.call_args_list[0].args[0])
        self.assertNotIn("--budget", run.call_args_list[1].args[0])

    def test_cbm_module_is_not_confused_with_a_data_file_of_the_same_name(self) -> None:
        script = """
print(json.dumps({"callers": {"cols": ["name"], "groups": [{"qn_prefix": "proj.app", "rows": [["main"]]}]}}))
"""
        res = self._ask_fake_peer("codebase-memory-mcp", script, {"a.py": "", "app/main.py": "", "app/main.ini": ""}, "a.py")
        self.assertEqual((res["ok"], res["files"]), (True, ["app/main.py"]))

    def test_cbm_c_function_is_in_the_file_with_its_body(self) -> None:
        script = """
print(json.dumps({"callers": {"cols": ["name"], "groups": [{"qn_prefix": "proj.lib.io", "rows": [["g"]]}]}}))
"""
        files = {"lib/a.c": "", "lib/io.h": "int g(int x);\n", "lib/io.c": "int g(int x)\n{ return f(x); }\n"}
        res = self._ask_fake_peer("codebase-memory-mcp", script, files, "lib/a.c")
        self.assertEqual((res["ok"], res["files"]), (True, ["lib/io.c"]))

    def test_local_peer_adapters_use_transitive_impact_commands(self) -> None:
        wt = Path("/tmp/wt")
        st = Path("/tmp/st")

        graphify = ra.PEER_ADAPTER_REGISTRY["graphify"]
        g_cmd = graphify.query_cmd(Path("/usr/bin/graphify"), wt, st, "proj", "target", "src/lib.py")
        self.assertIsNotNone(g_cmd)
        assert g_cmd is not None
        self.assertIn("affected", g_cmd)
        self.assertIn("--depth", g_cmd)
        self.assertEqual(g_cmd[g_cmd.index("--depth") + 1], "3")

        cbm = ra.PEER_ADAPTER_REGISTRY["codebase-memory-mcp"]
        cbm_cmd = cbm.query_cmd(Path("/usr/bin/codebase-memory-mcp"), wt, st, "proj", "target", "src/lib.py")
        self.assertIsNotNone(cbm_cmd)
        assert cbm_cmd is not None
        self.assertIn("trace_path", cbm_cmd)
        self.assertIn("--depth", cbm_cmd)
        self.assertEqual(cbm_cmd[cbm_cmd.index("--depth") + 1], "3")

        cg = ra.PEER_ADAPTER_REGISTRY["codegraph"]
        cg_cmd = cg.query_cmd(Path("/usr/bin/codegraph"), wt, st, "proj", "target", "src/lib.py")
        self.assertIsNotNone(cg_cmd)
        assert cg_cmd is not None
        self.assertIn("impact", cg_cmd)
        self.assertIn("--json", cg_cmd)

    def test_extract_peer_caller_files_handles_graphify_text_and_cbm_json(self) -> None:
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            wt = Path(tmp)
            (wt / "src").mkdir()
            (wt / "src" / "lib.py").write_text("def target(): pass\n")
            (wt / "src" / "caller.py").write_text("from src.lib import target\n")
            (wt / "src" / "test_caller.py").write_text("import src.caller\n")

            graphify_text = (
                "Affected nodes (depth <= 3):\n"
                "  - use_it (src/caller.py:12)\n"
                "  - test_use_it [src/test_caller.py:4:1]\n"
                "  - target (src/lib.py:1)\n"
            )
            self.assertEqual(
                ra.extract_peer_caller_files(graphify_text, wt, "src/lib.py"),
                ["src/caller.py", "src/test_caller.py"],
            )

            cbm_json = json.dumps(
                {
                    "call_chain": [
                        {"file_path": "src/caller.py", "function": "use_it"},
                        {"file_path": "src/test_caller.py", "function": "test_use_it"},
                        {"file_path": "src/lib.py", "function": "target"},
                    ]
                }
            )
            self.assertEqual(
                ra.extract_peer_caller_files(cbm_json, wt, "src/lib.py"),
                ["src/caller.py", "src/test_caller.py"],
            )

    def test_parse_peer_adapters_local_group_discovers_installed_local_peers(self) -> None:
        import tempfile
        from unittest import mock

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            fake_cg = root / "codegraph"
            fake_gf = root / "graphify"
            for bin_file in (fake_cg, fake_gf):
                bin_file.write_text("#!/bin/sh\nexit 0\n")
                bin_file.chmod(0o755)

            def _fake_which(name: str) -> str | None:
                if name == "codegraph":
                    return str(fake_cg)
                if name == "graphify":
                    return str(fake_gf)
                return None

            with mock.patch.object(ra.shutil, "which", side_effect=_fake_which):
                parsed = ra.parse_peer_adapters(["local"])
            self.assertEqual([a.name for a, _ in parsed], ["codegraph", "graphify"])

    def test_evaluate_experimental_verdicts_adopt_iterate_drop(self) -> None:
        # Passes all pre-stated hypothesis thresholds -> ADOPT
        passed = ra.evaluate_experimental_verdicts(
            {
                "devmap_suspects": {"hit_at_1": 0.60, "hit_at_5": 0.725, "mrr": 0.660, "median_wall_s": 0.130},
                "devmap_suspects_exp": {"hit_at_1": 0.65, "hit_at_5": 0.925, "mrr": 0.740, "median_wall_s": 0.150},
                "git_blame_recency": {"hit_at_5": 0.900},
            },
            suspects_rows=[
                {"devmap_suspects_exp": {"unavailable": ["symptom_ambiguous"], "candidates": 3}},
            ],
        )
        assert passed is not None
        self.assertEqual(passed["devmap_suspects_exp"]["verdict"], "PASSED")
        self.assertEqual(passed["devmap_suspects_exp"]["decision"], "ADOPT")
        self.assertEqual(passed["devmap_suspects_exp"]["ambiguous_zero_candidate_refusals"], 0)

        # Suspects ambiguous 0-candidate refusal -> REFUTED/ITERATE
        refuted = ra.evaluate_experimental_verdicts(
            {
                "devmap_suspects": {"hit_at_5": 0.725},
                "devmap_suspects_exp": {"hit_at_1": 0.60, "hit_at_5": 0.925, "mrr": 0.700, "median_wall_s": 0.15},
                "git_blame_recency": {"hit_at_5": 0.900},
            },
            suspects_rows=[
                {"devmap_suspects_exp": {"unavailable": ["symptom_ambiguous"], "candidates": 0}},
            ],
        )
        assert refuted is not None
        self.assertEqual(refuted["devmap_suspects_exp"]["verdict"], "REFUTED")
        self.assertEqual(refuted["devmap_suspects_exp"]["ambiguous_zero_candidate_refusals"], 1)

    def test_experimental_env_flag_forwarded_to_devmap_suspects(self) -> None:
        import subprocess
        from unittest import mock

        captured_envs: list[dict[str, str] | None] = []

        def fake_run_cmd(_cmd, cwd=None, timeout=60.0, extra_env=None):
            captured_envs.append(extra_env)
            return subprocess.CompletedProcess(
                args=["devmap"],
                returncode=0,
                stdout='{"resolution": "Available", "items": [], "suspects": [], "complete": true, "unavailable": []}',
                stderr="",
            )

        with mock.patch.object(ra, "run_cmd", side_effect=fake_run_cmd):
            ra.run_devmap_suspects(
                Path("devmap"),
                Path("db"),
                Path("wt"),
                "foo",
                "a.py",
                "abc123",
                extra_env={"DEVMAP_EXP_SUSPECTS_FUSION": "1"},
            )

        self.assertEqual(
            captured_envs,
            [
                {"DEVMAP_EXP_SUSPECTS_FUSION": "1"},
            ],
        )

    def test_the_experimental_arm_is_refused_for_a_new_run(self) -> None:
        import contextlib
        import io

        err = io.StringIO()
        with contextlib.redirect_stderr(err), self.assertRaises(SystemExit) as caught:
            ra.main(["--include-experimental-arms"])
        self.assertEqual(caught.exception.code, 2)
        self.assertIn("DEVMAP_EXP_SUSPECTS_FUSION", err.getvalue())

    def test_skipped_lsp_arm_is_reported_as_not_run(self) -> None:
        run = Path(ra.__file__).resolve().parents[1] / "results/accuracy/20261222-exp-receiver-suspects-fusion"
        rows = [
            row
            for row in map(json.loads, (run / "measurements.jsonl").read_text().splitlines())
            if "lsp" in row
        ]
        summary = json.loads((run / "summary.json").read_text())
        self.assertEqual(ra.aggregate_blast_arm(rows, "lsp"), summary["blast_radius"]["overall"]["lsp"])

        report = ra.render_report(summary)
        self.assertEqual(report.strip(), (run / "REPORT.md").read_text().strip())
        lsp_line = next(line for line in report.splitlines() if line.startswith("| LSP"))
        self.assertIn("not run", lsp_line)
        self.assertNotIn("%", lsp_line)
        self.assertNotIn("(0%)", report)

        latest = run.with_name("20261225-peer-impact")
        report = ra.render_report(json.loads((latest / "summary.json").read_text()))
        self.assertEqual(report.strip(), (latest / "REPORT.md").read_text().strip())
        self.assertIn("favours `rg`", report)

        # A run that did query a server and found nothing still shows its zeros.
        summary["blast_radius"]["overall"]["lsp"]["lsp_skipped_count"] = 0
        lsp_line = next(line for line in ra.render_report(summary).splitlines() if line.startswith("| LSP"))
        self.assertIn("0.0%", lsp_line)

    def test_codeql_blast_uses_3hop_impact_across_all_8_corpus_languages_and_fails_closed(self) -> None:
        import tempfile

        corpus = json.loads((Path(__file__).resolve().parent / "corpus.json").read_text())
        expected_codeql_lang = {
            "rust": "rust",
            "go": "go",
            "typescript": "javascript-typescript",
            "python": "python",
            "swift": "swift",
            "kotlin": "java-kotlin",
            "c": "cpp",
            "java": "java-kotlin",
        }
        expected_family = {
            "rust": "rust",
            "go": "go",
            "typescript": "javascript",
            "python": "python",
            "swift": "swift",
            "kotlin": "java-kotlin",
            "c": "cpp",
            "java": "java-kotlin",
        }
        cql = ra.PEER_ADAPTER_REGISTRY["github-codeql"]

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            wt = root / "wt"
            wt.mkdir()
            fake_codeql = root / "fake-codeql"
            fake_codeql.write_text(
                "#!/usr/bin/env python3\n"
                "import json, pathlib, sys\n"
                "args = sys.argv[1:]\n"
                "if args[:2] == ['query', 'run']:\n"
                "    ql = pathlib.Path(args[-1])\n"
                "    assert ql.name == 'impact.ql' and ql.is_file(), args\n"
                "    out_arg = [a for a in args if a.startswith('--output=')][0]\n"
                "    pathlib.Path(out_arg.split('=', 1)[1]).write_text(ql.parent.name)\n"
                "    sys.exit(0)\n"
                "if args[:2] == ['bqrs', 'decode']:\n"
                "    # Synthetic 4-hop chain (target <- hop1 <- hop2 <- hop3 <- hop4) with cycle (hop1 <-> hop2).\n"
                "    # impact.ql computes callsWithin3(caller, target) -> (caller_file, caller, target, target_file).\n"
                "    tuples = [\n"
                "        ['hop1.src', 'hop1', 'target', 'def.src'],\n"
                "        ['hop2.src', 'hop2', 'target', 'def.src'],\n"
                "        ['hop3.src', 'hop3', 'target', 'def.src'],\n"
                "        ['hop1.src', 'hop1', 'hop2', 'hop2.src'],\n"
                "        ['hop2.src', 'hop2', 'hop1', 'hop1.src'],\n"
                "        ['hop4.src', 'hop4', 'hop1', 'hop1.src'],\n"
                "        ['other_caller.src', 'other_c', 'target', 'other_def.src'],\n"
                "    ]\n"
                "    print(json.dumps({'#select': {'tuples': tuples}}))\n"
                "    sys.exit(0)\n"
                "sys.exit(2)\n"
            )
            fake_codeql.chmod(0o755)

            for repo in corpus["repositories"]:
                lang = repo["language"]
                st = root / f"st-{lang}"
                st.mkdir()
                build_cmd = cql.build_cmd(fake_codeql, wt, st, repo["name"], language=lang)
                self.assertIn(f"--language={expected_codeql_lang[lang]}", build_cmd, lang)
                res = ra.run_peer_blast_adapter(
                    cql, fake_codeql, wt, st, repo["name"], "target", "def.src", language=lang
                )
                self.assertTrue(res["ok"], (lang, res))
                self.assertEqual(res["files"], ["hop1.src", "hop2.src", "hop3.src"], lang)
                self.assertEqual((st / "codeql-bqrs" / "impact.bqrs").read_text(), expected_family[lang])

            # Unknown language must fail closed instead of silently falling back to python.
            with self.assertRaises(ValueError):
                ra.run_peer_blast_adapter(
                    cql, fake_codeql, wt, root / "st-unknown", "p", "target", "def.src", language="brainfuck"
                )

    def test_serena_blast_runs_bounded_3hop_bfs_with_session_reuse_and_cycle_termination(self) -> None:
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            wt = root / "wt"
            wt.mkdir()
            spawn_log = root / "spawns.log"
            call_log = root / "calls.jsonl"
            fake_serena = root / "fake-serena"
            fake_serena.write_text(
                "#!/usr/bin/env python3\n"
                "import json, pathlib, sys\n"
                f"spawn_log = pathlib.Path({str(spawn_log)!r})\n"
                f"call_log = pathlib.Path({str(call_log)!r})\n"
                "args = sys.argv[1:]\n"
                "if args and args[0] == 'start-mcp-server':\n"
                "    with spawn_log.open('a') as f:\n"
                "        f.write('spawn\\n')\n"
                "    graph = {\n"
                "        ('Svc/target', 'lib.py'): {'hop1.py': {'Function': [{'name_path': 'hop1'}]}},\n"
                "        ('hop1', 'hop1.py'): {'hop2.py': {'Method': [{'name_path': 'C/hop2'}]}, 'lib.py': {'Function': [{'name_path': 'Svc/target'}]}},\n"
                "        ('C/hop2', 'hop2.py'): {'hop3.py': {'Function': [{'name_path': 'hop3'}]}, 'hop1.py': {'Function': [{'name_path': 'hop1'}]}},\n"
                "        ('hop3', 'hop3.py'): {'hop4.py': {'Function': [{'name_path': 'hop4'}]}},\n"
                "    }\n"
                "    for line in sys.stdin:\n"
                "        req = json.loads(line)\n"
                "        if 'id' not in req: continue\n"
                "        m = req['method']\n"
                "        if m == 'initialize': res = {'protocolVersion': '2025-11-25', 'capabilities': {}}\n"
                "        elif m == 'tools/list': res = {'tools': [{'name': 'find_symbol'}, {'name': 'find_referencing_symbols'}]}\n"
                "        elif m == 'tools/call':\n"
                "            name = req['params']['name']\n"
                "            targs = req['params']['arguments']\n"
                "            with call_log.open('a') as f:\n"
                "                f.write(json.dumps({'tool': name, 'args': targs}) + '\\n')\n"
                "            if name == 'find_symbol':\n"
                "                res = {'structuredContent': {'result': json.dumps([\n"
                "                    {'name_path': 'Other/target', 'relative_path': 'other.py', 'kind': 'Method'},\n"
                "                    {'name_path': 'Svc/target', 'relative_path': 'lib.py', 'kind': 'Method'},\n"
                "                ])}}\n"
                "            elif name == 'find_referencing_symbols':\n"
                "                key = (targs.get('name_path'), targs.get('relative_path'))\n"
                "                res = {'structuredContent': {'result': json.dumps(graph.get(key, {}))}}\n"
                "            else:\n"
                "                res = {}\n"
                "        else: res = {}\n"
                "        print(json.dumps({'jsonrpc': '2.0', 'id': req['id'], 'result': res}), flush=True)\n"
                "    sys.exit(0)\n"
                "sys.exit(2)\n"
            )
            fake_serena.chmod(0o755)
            ser = ra.PEER_ADAPTER_REGISTRY["serena"]
            st_ser = root / "st-ser"
            st_ser.mkdir()
            res = ra.run_peer_blast_adapter(
                ser, fake_serena, wt, st_ser, "p", "target", "lib.py", language="python"
            )
            self.assertTrue(res["ok"], res)
            # 1-hop, 2-hop, 3-hop included; 4-hop and def_file excluded.
            self.assertEqual(res["files"], ["hop1.py", "hop2.py", "hop3.py"])
            # Single persistent MCP server session reused for the entire case.
            self.assertEqual(len(spawn_log.read_text().splitlines()), 1)
            calls = [json.loads(line) for line in call_log.read_text().splitlines()]
            self.assertEqual(calls[0]["tool"], "find_symbol")
            ref_calls = [c["args"] for c in calls if c["tool"] == "find_referencing_symbols"]
            # Disambiguated root (Svc/target, lib.py), then hop1, then C/hop2; hop3 is NOT queried (would be hop 4).
            self.assertEqual(
                ref_calls,
                [
                    {"name_path": "Svc/target", "relative_path": "lib.py"},
                    {"name_path": "hop1", "relative_path": "hop1.py"},
                    {"name_path": "C/hop2", "relative_path": "hop2.py"},
                ],
            )


if __name__ == "__main__":
    unittest.main()
