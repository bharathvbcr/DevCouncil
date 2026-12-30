import tempfile
import unittest
from pathlib import Path

from benchmarks.lsp_build_bench import (
    EdgeRecord,
    TruthRow,
    aggregate_results,
    parse_edges_tsv,
    render_markdown_report,
    score_edges_against_truth,
)


class LspBuildBenchTest(unittest.TestCase):
    def test_parse_and_score_edges_with_lsp_lift_and_forbid(self) -> None:
        tsv = "\n".join(
            [
                "# comment",
                "r.1\tC1\ta.rs::caller\tb.rs::target_one\tedge\tmust\t\tbasic",
                "r.2\tC2\ta.rs::caller\tb.rs::target_two|b.rs::alt_two\tedge\tmust\t\talt",
                "r.3\tC3\ta.rs::caller\tb.rs::forbidden\tforbid\tmust\t\tno high edge",
            ]
        )
        with tempfile.TemporaryDirectory() as td:
            p = Path(td) / "edges.tsv"
            p.write_text(tsv, encoding="utf-8")
            rows = parse_edges_tsv(p, "rust")

        self.assertEqual(len(rows), 3)

        base_edges = [
            EdgeRecord("a.rs::caller", "b.rs::target_one", "Calls", 0.95, "ImportScoped"),
        ]
        lsp_edges = base_edges + [
            EdgeRecord("a.rs::caller", "b.rs::alt_two", "Calls", 0.9, "LanguageServer"),
        ]

        base = score_edges_against_truth(rows, base_edges)
        lsp = score_edges_against_truth(rows, lsp_edges)

        self.assertEqual(base["expected_found"], 1)
        self.assertEqual(base["expected_total"], 2)
        self.assertEqual(base["false_positives"], 0)
        self.assertEqual(base["precision"], 1.0)

        self.assertEqual(lsp["expected_found"], 2)
        self.assertEqual(lsp["lsp_edges_total"], 1)
        self.assertEqual(lsp["lsp_precision"], 1.0)

        # Adding a forbidden HIGH edge drops precision and records per-edge diagnostics.
        bad_edges = lsp_edges + [
            EdgeRecord("a.rs::caller", "b.rs::forbidden", "Calls", 0.9, "LanguageServer"),
        ]
        bad = score_edges_against_truth(rows, bad_edges)
        self.assertEqual(bad["false_positives"], 1)
        self.assertEqual(bad["lsp_false_positives"], 1)
        self.assertLess(bad["lsp_precision"], 1.0)
        self.assertEqual(
            bad["false_positive_details"],
            [
                {
                    "source": "a.rs::caller",
                    "target": "b.rs::forbidden",
                    "edge_kind": "Calls",
                    "confidence": 0.9,
                    "resolution": "LanguageServer",
                    "rule_kind": "forbid",
                    "row_id": "r.3",
                    "is_lsp": True,
                }
            ],
        )

    def test_precision_counts_only_high_forbidden_edges(self) -> None:
        def row(row_id: str, target: str, kind: str) -> TruthRow:
            return TruthRow(
                "rust", row_id, "C1", "a.rs::caller", ((target,),), kind, "must", (), ""
            )

        rows = [
            row("r1", "b.rs::good", "edge"),
            row("r2", "b.rs::bad", "forbid_any_tier"),
        ]
        good = EdgeRecord("a.rs::caller", "b.rs::good", "Calls", 0.95, "ImportScoped")
        low = EdgeRecord("a.rs::caller", "b.rs::bad", "Calls", 0.5, "UniqueGlobal")
        high = EdgeRecord("a.rs::caller", "b.rs::bad", "Calls", 0.9, "UniqueGlobal")

        scored = score_edges_against_truth(rows, [good, low])
        self.assertEqual(scored["precision"], 1.0)
        self.assertEqual(scored["false_positives"], 0)
        self.assertEqual(scored["lower_tier_violations"], 1)
        self.assertEqual(scored["false_positive_details"], [])
        self.assertEqual(len(scored["lower_tier_violation_details"]), 1)
        self.assertEqual(scored["lower_tier_violation_details"][0]["rule_kind"], "forbid_any_tier")

        scored = score_edges_against_truth(rows, [good, high])
        self.assertEqual(scored["precision"], 0.5)
        self.assertEqual(scored["false_positives"], 1)
        self.assertEqual(scored["lower_tier_violations"], 0)
        self.assertEqual(len(scored["false_positive_details"]), 1)
        self.assertEqual(scored["false_positive_details"][0]["rule_kind"], "forbid_any_tier")
        self.assertEqual(scored["lower_tier_violation_details"], [])

    def test_render_markdown_includes_false_positive_diagnostics(self) -> None:
        fixture = {
            "fixture": "rust",
            "rounds": 1,
            "baseline": {
                "median_wall_ms": 100.0,
                "median_rss_mb": 40.0,
                "unresolved_ledger_rows": 2,
                "precision": 1.0,
                "expected_found": 1,
                "expected_total": 1,
                "expected_recall": 1.0,
                "must_found": 1,
                "must_total": 1,
                "must_recall": 1.0,
                "false_positives": 0,
                "false_positive_details": [],
                "judged_high_edges": 1,
            },
            "lsp": {
                "median_wall_ms": 200.0,
                "median_rss_mb": 80.0,
                "unresolved_ledger_rows": 1,
                "precision": 0.5,
                "expected_found": 1,
                "expected_total": 1,
                "expected_recall": 1.0,
                "must_found": 1,
                "must_total": 1,
                "must_recall": 1.0,
                "false_positives": 1,
                "false_positive_details": [
                    {
                        "source": "a.rs::caller",
                        "target": "b.rs::forbidden",
                        "edge_kind": "Calls",
                        "confidence": 0.9,
                        "resolution": "LanguageServer",
                        "rule_kind": "forbid",
                        "row_id": "r.3",
                        "is_lsp": True,
                    }
                ],
                "judged_high_edges": 2,
                "lsp_edges_added": 1,
                "lsp_sites_resolved": 1,
                "lsp_sites_left_unresolved": 1,
                "lsp_edges_judged": 1,
                "lsp_false_positives": 1,
                "lsp_precision": 0.0,
                "servers_ran": 1,
                "servers_did_not_run": 0,
                "skipped_languages_count": 0,
                "did_not_run_total": 0,
                "servers": [],
                "skipped_languages": [],
            },
            "delta": {
                "baseline_missed_expected": 0,
                "newly_resolved_expected_count": 0,
                "newly_resolved_expected_ids": [],
                "regressed_expected_ids": [],
                "unresolved_expected_recall": None,
                "wall_ms_delta": 100.0,
                "wall_ratio": 2.0,
                "rss_mb_delta": 40.0,
            },
        }
        agg = aggregate_results([fixture])
        summary = {
            "schema_version": 1,
            "git_head": "deadbeef",
            "platform": "linux/x86_64",
            "rounds": 1,
            "lsp_timeout_s": 45,
            "local_servers": {"rust-analyzer": "/usr/bin/rust-analyzer"},
            "aggregate": agg,
            "fixtures": [fixture],
        }
        md = render_markdown_report(summary)
        self.assertIn("## False-Positive Edge Diagnostics (HIGH Confidence)", md)
        self.assertIn("`a.rs::caller`", md)
        self.assertIn("`b.rs::forbidden`", md)
        self.assertIn("`LanguageServer`", md)
        self.assertIn("`forbid`", md)

    def test_aggregate_and_render_markdown(self) -> None:
        fixture = {
            "fixture": "rust",
            "rounds": 3,
            "baseline": {
                "median_wall_ms": 120.0,
                "median_rss_mb": 45.0,
                "unresolved_ledger_rows": 10,
                "precision": 1.0,
                "expected_found": 8,
                "expected_total": 10,
                "expected_recall": 0.8,
                "must_found": 8,
                "must_total": 10,
                "must_recall": 0.8,
                "false_positives": 0,
                "judged_high_edges": 8,
            },
            "lsp": {
                "median_wall_ms": 950.0,
                "median_rss_mb": 210.0,
                "unresolved_ledger_rows": 8,
                "precision": 1.0,
                "expected_found": 10,
                "expected_total": 10,
                "expected_recall": 1.0,
                "must_found": 10,
                "must_total": 10,
                "must_recall": 1.0,
                "false_positives": 0,
                "judged_high_edges": 10,
                "lsp_edges_added": 2,
                "lsp_sites_resolved": 2,
                "lsp_sites_left_unresolved": 8,
                "lsp_edges_judged": 2,
                "lsp_false_positives": 0,
                "lsp_precision": 1.0,
                "servers_ran": 1,
                "servers_did_not_run": 0,
                "skipped_languages_count": 0,
                "did_not_run_total": 0,
                "servers": [],
                "skipped_languages": [],
            },
            "delta": {
                "baseline_missed_expected": 2,
                "newly_resolved_expected_count": 2,
                "newly_resolved_expected_ids": ["r.1", "r.2"],
                "regressed_expected_ids": [],
                "unresolved_expected_recall": 1.0,
                "wall_ms_delta": 830.0,
                "wall_ratio": 7.917,
                "rss_mb_delta": 165.0,
            },
        }
        agg = aggregate_results([fixture])
        self.assertEqual(agg["fixtures_evaluated"], 1)
        self.assertEqual(agg["unresolved_expected_recall_active_lsp_fixtures"], 1.0)
        summary = {
            "schema_version": 1,
            "git_head": "deadbeef",
            "platform": "linux/x86_64",
            "rounds": 3,
            "lsp_timeout_s": 45,
            "local_servers": {"rust-analyzer": "/usr/bin/rust-analyzer", "pyright": None},
            "aggregate": agg,
            "fixtures": [fixture],
        }
        md = render_markdown_report(summary)
        self.assertIn("Offline `devmap build` vs `devmap build --lsp` Accuracy Benchmark", md)
        self.assertIn("`rust`", md)

        # No server ran anywhere: active-LSP figures are absent, not "None".
        fixture["lsp"]["servers_ran"] = 0
        summary["aggregate"] = aggregate_results([fixture])
        self.assertNotIn("None", render_markdown_report(summary))


if __name__ == "__main__":
    unittest.main()
