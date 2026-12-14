#!/usr/bin/env python3
"""Verify that rust/testdata/accuracy/record.json matches active schema constants.

Fails immediately (non-zero exit) when record.json lags behind the active
`devmap-store` (`CURRENT_SCHEMA_VERSION`) or `devmap-extract`
(`EXTRACTION_SCHEMA_VERSION`) schema constants — for example, a stale schema 27
record while the codebase has moved to schema 30+.
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from pathlib import Path
from typing import Any, Dict, Optional, Tuple


REPO_ROOT = Path(__file__).resolve().parents[2]
STORE_SCHEMA_RS = REPO_ROOT / "rust/devmap-store/src/schema.rs"
EXTRACT_CACHE_RS = REPO_ROOT / "rust/devmap-extract/src/cache.rs"
SCHEMA_MANIFEST = REPO_ROOT / "protocols/schema-versions/v1.json"
DEFAULT_RECORD_PATH = REPO_ROOT / "rust/testdata/accuracy/record.json"


def read_active_schema_versions(repo_root: Path = REPO_ROOT) -> Tuple[int, str]:
    """Read active store and extraction schema constants directly from Rust source."""
    store_rs = (repo_root / "rust/devmap-store/src/schema.rs").read_text(encoding="utf-8")
    m_store = re.search(r"pub\s+const\s+CURRENT_SCHEMA_VERSION\s*:\s*i32\s*=\s*(\d+)\s*;", store_rs)
    if not m_store:
        raise RuntimeError("Could not parse CURRENT_SCHEMA_VERSION from rust/devmap-store/src/schema.rs")
    store_schema = int(m_store.group(1))

    extract_rs = (repo_root / "rust/devmap-extract/src/cache.rs").read_text(encoding="utf-8")
    m_extract = re.search(r'pub\s+const\s+EXTRACTION_SCHEMA_VERSION\s*:\s*&str\s*=\s*"([^"]+)"\s*;', extract_rs)
    if not m_extract:
        raise RuntimeError("Could not parse EXTRACTION_SCHEMA_VERSION from rust/devmap-extract/src/cache.rs")
    extraction_schema = m_extract.group(1)

    manifest_path = repo_root / "protocols/schema-versions/v1.json"
    if manifest_path.is_file():
        manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
        m_store_v = manifest.get("devmap_store", {}).get("current_schema_version")
        m_extract_v = manifest.get("devmap_formats", {}).get("extraction_schema_version")
        if m_store_v != store_schema or str(m_extract_v) != str(extraction_schema):
            raise RuntimeError(
                f"protocols/schema-versions/v1.json ({m_store_v}/{m_extract_v}) "
                f"disagrees with Rust constants ({store_schema}/{extraction_schema})"
            )

    return store_schema, extraction_schema


def extract_record_schemas(record: Dict[str, Any]) -> Tuple[Optional[int], Optional[str]]:
    """Extract (store_schema, extraction_schema) recorded in record.json."""
    store_schema: Optional[int] = None
    extraction_schema: Optional[str] = None

    # Explicit structured fields take precedence when present.
    if isinstance(record.get("store_schema_version"), int):
        store_schema = record["store_schema_version"]
    elif isinstance(record.get("store_schema"), int):
        store_schema = record["store_schema"]

    if record.get("extraction_schema_version") is not None:
        extraction_schema = str(record["extraction_schema_version"])
    elif record.get("extraction_schema") is not None:
        extraction_schema = str(record["extraction_schema"])

    # Fall back to parsing `built_from`, e.g.:
    # "devmap 0.2.4 (store schema 27, code graph schema 2, build ...)"
    built_from = str(record.get("built_from", ""))
    if store_schema is None:
        m = re.search(r"store\s+schema\s+(\d+)", built_from, re.IGNORECASE)
        if m:
            store_schema = int(m.group(1))
    if extraction_schema is None:
        m = re.search(r"extract(?:ion)?\s+schema\s+([0-9A-Za-z._-]+)", built_from, re.IGNORECASE)
        if m:
            extraction_schema = m.group(1)

    return store_schema, extraction_schema


def check_record_freshness(
    record: Dict[str, Any],
    expected_store_schema: int,
    expected_extraction_schema: str,
) -> Dict[str, Any]:
    """Compare record.json schema versions against active constants."""
    rec_store, rec_extract = extract_record_schemas(record)
    errors = []
    if rec_store is None:
        errors.append("record.json does not declare a devmap-store schema version")
    elif rec_store != expected_store_schema:
        errors.append(
            f"stale store schema in record.json: recorded {rec_store}, "
            f"active devmap-store CURRENT_SCHEMA_VERSION is {expected_store_schema}"
        )

    if rec_extract is None:
        errors.append(
            "record.json does not declare an extraction schema version "
            f"(active EXTRACTION_SCHEMA_VERSION is {expected_extraction_schema})"
        )
    elif str(rec_extract) != str(expected_extraction_schema):
        errors.append(
            f"stale extraction schema in record.json: recorded {rec_extract}, "
            f"active devmap-extract EXTRACTION_SCHEMA_VERSION is {expected_extraction_schema}"
        )

    return {
        "passed": len(errors) == 0,
        "expected_store_schema": expected_store_schema,
        "expected_extraction_schema": expected_extraction_schema,
        "recorded_store_schema": rec_store,
        "recorded_extraction_schema": rec_extract,
        "errors": errors,
    }


def main(argv: Optional[list[str]] = None) -> int:
    parser = argparse.ArgumentParser(description="Check accuracy record.json schema freshness.")
    parser.add_argument(
        "--record",
        type=Path,
        default=DEFAULT_RECORD_PATH,
        help="Path to record.json (default: rust/testdata/accuracy/record.json)",
    )
    parser.add_argument("--json", action="store_true", help="Emit JSON result to stdout")
    args = parser.parse_args(argv)

    expected_store, expected_extract = read_active_schema_versions(REPO_ROOT)
    record = json.loads(args.record.read_text(encoding="utf-8"))
    result = check_record_freshness(record, expected_store, expected_extract)

    if args.json:
        print(json.dumps(result, indent=2))
    else:
        if result["passed"]:
            print(
                f"OK: {args.record} matches active schemas "
                f"(store={expected_store}, extraction={expected_extract})"
            )
        else:
            print(f"FAIL: {args.record} schema freshness check failed:", file=sys.stderr)
            for err in result["errors"]:
                print(f"  - {err}", file=sys.stderr)

    return 0 if result["passed"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
