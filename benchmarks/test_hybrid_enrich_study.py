#!/usr/bin/env python3
"""The hybrid enrichment harness refuses what it cannot vouch for."""
from __future__ import annotations

import json
from pathlib import Path
import sys
import tempfile
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))

import hybrid_enrich_study as study


class RefusalTests(unittest.TestCase):
    def manifest(self, directory: str) -> Path:
        path = Path(directory) / "oracle.json"
        path.write_text(json.dumps({"edges": []}), encoding="utf-8")
        return path

    def test_an_unverified_indexer_digest_is_refused_unless_asked_for(self) -> None:
        refusal = study.cb.BenchError("oracle has no verified indexer digest")
        with tempfile.TemporaryDirectory() as directory:
            path = self.manifest(directory)
            with mock.patch.object(study.cb, "load_scip_manifest", side_effect=refusal):
                with self.assertRaises(study.cb.BenchError):
                    study._load_oracle_manifest(path)
                manifest, digest = study._load_oracle_manifest(path, allow_unverified=True)
        self.assertEqual(manifest, {"edges": []})
        self.assertEqual(digest, "unverified indexer digest")

    def test_another_refusal_is_not_waived(self) -> None:
        refusal = study.cb.BenchError("oracle is malformed")
        with tempfile.TemporaryDirectory() as directory:
            with mock.patch.object(study.cb, "load_scip_manifest", side_effect=refusal):
                with self.assertRaises(study.cb.BenchError):
                    study._load_oracle_manifest(self.manifest(directory), allow_unverified=True)

    def test_a_binary_that_ignores_the_flag_is_refused(self) -> None:
        answer = mock.Mock(returncode=0, stdout=json.dumps({"lsp": None}), stderr="")
        with mock.patch.object(study.ra, "run_cmd", return_value=answer):
            study.build_devmap_index(Path("devmap"), Path("db"), Path("wt"), hybrid_enrich=False)
            with self.assertRaisesRegex(SystemExit, "DEVMAP_EXP_HYBRID_ENRICH"):
                study.build_devmap_index(Path("devmap"), Path("db"), Path("wt"), hybrid_enrich=True)


if __name__ == "__main__":
    unittest.main()
