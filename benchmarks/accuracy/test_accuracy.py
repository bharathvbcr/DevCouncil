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

            impact_walls = iter([0.10, 0.20, 0.40, 0.11, 0.21, 0.41])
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
                "if [ \"$1\" = \"callers\" ]; then\n"
                "  echo '{\"callers\": [{\"file_path\": \"caller.rs\"}, {\"file_path\": \"lib.rs\"}]}'\n"
                "  exit 0\n"
                "fi\n"
                "exit 1\n"
            )
            fake_cg.chmod(0o755)

            # Mock CBM binary that verifies offline_env() and isolated CBM_CACHE_DIR
            fake_cbm = root / "fake-cbm"
            fake_cbm.write_text(
                "#!/bin/sh\n"
                "if [ \"$1\" = \"--version\" ]; then echo '0.10.8'; exit 0; fi\n"
                "if [ -z \"$CBM_CACHE_DIR\" ] || [ \"$NO_PROXY\" != \"*\" ]; then\n"
                "  echo 'isolated offline env missing' >&2; exit 2\n"
                "fi\n"
                "if [ \"$2\" = \"index_repository\" ]; then exit 0; fi\n"
                "if [ \"$2\" = \"trace_call_path\" ]; then\n"
                "  echo '{\"results\": [{\"file\": \"caller.rs\"}]}'\n"
                "  exit 0\n"
                "fi\n"
                "exit 1\n"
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


if __name__ == "__main__":
    unittest.main()
