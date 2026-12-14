"""Tests for DevCouncil calibration harness and record.json schema freshness gate."""

from __future__ import annotations

import json
import sys
import tempfile
from pathlib import Path

TOOLS_DIR = Path(__file__).resolve().parent
sys.path.insert(0, str(TOOLS_DIR))

from check_record_schema import (  # noqa: E402
    DEFAULT_RECORD_PATH,
    REPO_ROOT,
    check_record_freshness,
    extract_record_schemas,
    read_active_schema_versions,
)
from dead_symbol_harness import (  # noqa: E402
    create_local_go_fixture,
    delete_symbol_declaration,
    evaluate_calibration_report,
    resolve_devmap_binary,
    verify_corpus_deletion,
)


def test_stale_schema_27_record_fails_immediately():
    active_store, active_extract = read_active_schema_versions(REPO_ROOT)
    assert active_store >= 30
    stale_record = {
        "built_from": "devmap 0.2.4 (store schema 27, code graph schema 2, build 2b8762cca6dc)"
    }
    res = check_record_freshness(stale_record, active_store, active_extract)
    assert res["passed"] is False
    assert res["recorded_store_schema"] == 27
    assert any("stale store schema" in e for e in res["errors"])


def test_committed_stale_record_json_is_caught():
    active_store, active_extract = read_active_schema_versions(REPO_ROOT)
    committed = json.loads(DEFAULT_RECORD_PATH.read_text(encoding="utf-8"))
    rec_store, rec_extract = extract_record_schemas(committed)
    res = check_record_freshness(committed, active_store, active_extract)
    if rec_store != active_store or str(rec_extract) != str(active_extract):
        assert res["passed"] is False
    else:
        assert res["passed"] is True


def test_matching_schema_record_passes():
    active_store, active_extract = read_active_schema_versions(REPO_ROOT)
    fresh_record = {
        "store_schema_version": active_store,
        "extraction_schema_version": active_extract,
        "built_from": f"devmap 0.2.5 (store schema {active_store}, extract schema {active_extract})",
    }
    res = check_record_freshness(fresh_record, active_store, active_extract)
    assert res["passed"] is True
    assert res["errors"] == []


def test_breakage_gate_fails_above_5_percent():
    report = evaluate_calibration_report(
        corpus_results=[
            {
                "name": "sample-go",
                "language": "go",
                "confident_candidates": 20,
                "tested": 20,
                "skipped_uneditable": 0,
                "breakage_count": 2,
                "breakage_rate": 0.10,
                "trials": [],
            }
        ],
        store_schema=39,
        extraction_schema="123",
        max_breakage_rate=0.05,
    )
    assert report["summary"]["passed"] is False
    assert report["summary"]["aggregate_breakage_rate"] == 0.10
    assert len(report["summary"]["failures"]) >= 1


def test_breakage_gate_passes_at_or_below_5_percent():
    report = evaluate_calibration_report(
        corpus_results=[
            {
                "name": "sample-go",
                "language": "go",
                "confident_candidates": 20,
                "tested": 20,
                "skipped_uneditable": 0,
                "breakage_count": 1,
                "breakage_rate": 0.05,
                "trials": [],
            }
        ],
        store_schema=39,
        extraction_schema="123",
        max_breakage_rate=0.05,
    )
    assert report["summary"]["passed"] is True
    assert report["summary"]["failures"] == []


def test_delete_symbol_declaration_go():
    with tempfile.TemporaryDirectory() as tmp:
        p = Path(tmp) / "main.go"
        p.write_text("package main\n\nfunc keep() {}\n\nfunc deadFn() {\n\tprintln(1)\n}\n", encoding="utf-8")
        assert delete_symbol_declaration(p, "deadFn", "go") is True
        content = p.read_text(encoding="utf-8")
        assert "deadFn" not in content
        assert "func keep()" in content


def test_end_to_end_local_go_fixture_with_real_devmap():
    devmap_bin = resolve_devmap_binary()
    with tempfile.TemporaryDirectory() as tmp:
        repo = create_local_go_fixture(Path(tmp))
        res = verify_corpus_deletion(
            devmap_bin=devmap_bin,
            repo_dir=repo,
            name="local-go-fixture",
            language="go",
            compile_cmd=["go", "build", "./..."],
            test_compile_cmd=["go", "test", "-run=^$", "./..."],
        )
        assert res["tested"] == 2
        assert res["breakage_count"] == 0
        assert res["breakage_rate"] == 0.0


if __name__ == "__main__":
    for _name in sorted(dir()):
        if _name.startswith("test_"):
            globals()[_name]()
            print(f"PASS {_name}")

