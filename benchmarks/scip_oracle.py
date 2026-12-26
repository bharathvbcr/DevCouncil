#!/usr/bin/env python3
"""Offline compiler-derived SCIP caller oracle generator.

Invokes pinned language-native SCIP indexers (`scip-python`, `scip-go`,
`rust-analyzer scip`, `scip-typescript`) on pinned third-party repositories,
verifies binary SHA-256 digests and exact Git commits, extracts compiler-verified
definitions and direct caller edges normalized to repository-relative
`(file, symbol, line)` tuples, classifies each edge as `direct`, `namesake`, or
`interface`, and writes a deterministic JSON truth manifest outside the indexed
repository tree.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import platform
import re
import subprocess
import tempfile
from typing import Any

from map_bench import BenchError, run

SCHEMA_VERSION = "scip-caller-oracle/v1"
STRATA = ("direct", "namesake", "interface")

# SCIP SymbolRole bitmask values (from sourcegraph/scip scip.proto).
ROLE_DEFINITION = 0x1
ROLE_IMPORT = 0x2
ROLE_WRITE_ACCESS = 0x4
ROLE_READ_ACCESS = 0x8
ROLE_GENERATED = 0x10
ROLE_TEST = 0x20
ROLE_FORWARD_DEFINITION = 0x40

# SCIP SymbolInformation.Kind enum values (from sourcegraph/scip scip.proto).
CALLABLE_KINDS = {
    9,   # Constructor
    17,  # Function
    25,  # Macro
    26,  # Method
    66,  # AbstractMethod
    72,  # Accessor
    18,  # Getter
    45,  # Setter
    67,  # MethodSpecification (Go interface method)
    68,  # ProtocolMethod
    69,  # PureVirtualMethod
    70,  # TraitMethod
    76,  # SingletonMethod
    80,  # StaticMethod
}
INTERFACE_KINDS = {
    21,  # Interface
    42,  # Protocol
    53,  # Trait
    66,  # AbstractMethod
    67,  # MethodSpecification
    68,  # ProtocolMethod
    69,  # PureVirtualMethod
    70,  # TraitMethod
}
INTERFACE_KIND_NAMES = {"Interface", "Protocol", "Trait", "AbstractMethod"}
CALLABLE_KIND_NAMES = {
    "Constructor", "Function", "Macro", "Method", "AbstractMethod", "Accessor", "StaticMethod"
}

# Pinned SCIP indexer specifications. `sha256` defaults to `None` so oracle
# generation fails closed unless callers supply an exact expected SHA-256 digest
# in the oracle config (or populate `sha256_by_platform` with verified digests
# for their target platform).
PINNED_INDEXERS: dict[str, dict[str, Any]] = {
    "python": {
        "name": "scip-python",
        "version": "0.6.8",
        "lockfile": "npm:@sourcegraph/scip-python@0.6.8",
        "sha256": None,
        "sha256_by_platform": {},
        "argv_template": ["{binary}", "index", ".", "--output", "{output}"],
    },
    "go": {
        "name": "scip-go",
        "version": "0.2.10",
        "lockfile": "go:github.com/scip-code/scip-go/cmd/scip-go@v0.2.10",
        "sha256": None,
        "sha256_by_platform": {},
        "argv_template": ["{binary}", "--output", "{output}"],
    },
    "rust": {
        "name": "rust-analyzer",
        "version": "1.97.0",
        "lockfile": "rustup:stable/rust-analyzer@1.97.0",
        "sha256": None,
        "sha256_by_platform": {},
        "argv_template": ["{binary}", "scip", ".", "--output", "{output}"],
    },
    "typescript": {
        "name": "scip-typescript",
        "version": "0.6.2",
        "lockfile": "npm:@sourcegraph/scip-typescript@0.6.2",
        "sha256": None,
        "sha256_by_platform": {},
        "argv_template": ["{binary}", "index", "--output", "{output}"],
    },
}


def current_platform_key() -> str:
    """Return normalized `<os>-<arch>` key used in PINNED_INDEXERS."""
    sys_name = platform.system().lower()
    machine = platform.machine().lower()
    arch_map = {"amd64": "x86_64", "x86_64": "x86_64", "aarch64": "arm64", "arm64": "arm64"}
    return f"{sys_name}-{arch_map.get(machine, machine)}"


def resolve_pinned_sha256(
    language: str,
    indexer_spec: dict[str, Any] | None = None,
    platform_key: str | None = None,
) -> str:
    """Resolve and validate the pinned SHA-256 digest for `language` and platform."""
    spec = PINNED_INDEXERS.get(language)
    if spec is None:
        raise BenchError(f"unsupported SCIP language: {language!r}")
    candidate: str | None = None
    if indexer_spec and indexer_spec.get("sha256"):
        candidate = str(indexer_spec["sha256"])
    else:
        plat = platform_key or current_platform_key()
        by_plat = spec.get("sha256_by_platform") or {}
        candidate = by_plat.get(plat) or spec.get("sha256")
    if not candidate or not re.fullmatch(r"[0-9a-fA-F]{64}", candidate):
        raise BenchError(f"missing or invalid pinned SHA-256 digest for {language} ({platform_key or current_platform_key()})")
    return candidate.lower()

# Default pinned third-party repositories (one per supported language).
PINNED_REPOSITORIES: tuple[dict[str, str], ...] = (
    {
        "name": "click",
        "language": "python",
        "url": "https://github.com/pallets/click.git",
        "commit": "cdab890e57a30a9f437b88ce9652f7bfce980c1f",
    },
    {
        "name": "cobra",
        "language": "go",
        "url": "https://github.com/spf13/cobra.git",
        "commit": "376f2a6470210489e0c1a0f32e58584592c3e52a",
    },
    {
        "name": "ripgrep",
        "language": "rust",
        "url": "https://github.com/BurntSushi/ripgrep.git",
        "commit": "119a58a400ea948c2d2b0cd4ec58361e74478641",
    },
    {
        "name": "zod",
        "language": "typescript",
        "url": "https://github.com/colinhacks/zod.git",
        "commit": "32225368a73831489937c6d7540595d32820b278",
    },
)


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def verify_binary_sha256(binary_path: Path, expected_sha256: str) -> str:
    """Verify that an indexer binary exists and matches its pinned SHA-256."""
    if not expected_sha256 or not re.fullmatch(r"[0-9a-fA-F]{64}", expected_sha256):
        raise BenchError(f"invalid pinned SHA-256 digest for {binary_path}: {expected_sha256!r}")
    resolved = binary_path.resolve()
    if not resolved.is_file():
        raise BenchError(f"SCIP indexer binary not found: {binary_path}")
    actual = sha256_file(resolved)
    if actual.lower() != expected_sha256.lower():
        raise BenchError(
            f"SCIP indexer SHA-256 mismatch for {binary_path}: "
            f"expected {expected_sha256.lower()}, got {actual.lower()}"
        )
    return actual.lower()


def clone_pinned_repo(repo_source: str, commit: str, dest: Path) -> str:
    """Clone a repository and verify checkout matches the exact pinned commit SHA."""
    if not re.fullmatch(r"[0-9a-fA-F]{40}", commit):
        raise BenchError(f"pinned repository commit must be a full 40-char SHA: {commit!r}")
    run(["git", "clone", "--quiet", "--no-hardlinks", "--no-checkout", repo_source, str(dest)], cwd=dest.parent)
    run(["git", "-c", "core.hooksPath=/dev/null", "checkout", "--quiet", "--detach", commit], cwd=dest)
    actual = run(["git", "rev-parse", "HEAD"], cwd=dest).stdout.strip()
    if actual.lower() != commit.lower():
        raise BenchError(f"checked-out commit {actual} differs from pinned commit {commit}")
    return actual.lower()


# ---------------------------------------------------------------------------
# Pure-Python SCIP protobuf wire-format decoder (sourcegraph/scip scip.proto)
# ---------------------------------------------------------------------------

def _read_varint(buf: bytes, pos: int) -> tuple[int, int]:
    result = 0
    shift = 0
    while pos < len(buf):
        byte = buf[pos]
        pos += 1
        result |= (byte & 0x7F) << shift
        if not (byte & 0x80):
            return result, pos
        shift += 7
        if shift > 64:
            raise BenchError("corrupt protobuf varint in SCIP index")
    raise BenchError("truncated protobuf varint in SCIP index")


def _iter_fields(buf: bytes):
    pos = 0
    end = len(buf)
    while pos < end:
        tag, pos = _read_varint(buf, pos)
        field_num = tag >> 3
        wire_type = tag & 0x7
        if wire_type == 0:
            val, pos = _read_varint(buf, pos)
            yield field_num, wire_type, val
        elif wire_type == 1:
            if pos + 8 > end:
                raise BenchError("truncated fixed64 field in SCIP index")
            yield field_num, wire_type, buf[pos:pos + 8]
            pos += 8
        elif wire_type == 2:
            length, pos = _read_varint(buf, pos)
            if pos + length > end:
                raise BenchError("truncated length-delimited field in SCIP index")
            yield field_num, wire_type, buf[pos:pos + length]
            pos += length
        elif wire_type == 5:
            if pos + 4 > end:
                raise BenchError("truncated fixed32 field in SCIP index")
            yield field_num, wire_type, buf[pos:pos + 4]
            pos += 4
        else:
            raise BenchError(f"unsupported protobuf wire type {wire_type} in SCIP index")


def _decode_packed_int32(buf: bytes) -> list[int]:
    values = []
    pos = 0
    while pos < len(buf):
        val, pos = _read_varint(buf, pos)
        if val >= (1 << 31):
            val -= (1 << 32)
        values.append(val)
    return values


def _decode_tool_info(buf: bytes) -> dict[str, Any]:
    tool: dict[str, Any] = {"name": "", "version": "", "arguments": []}
    for field_num, wire_type, val in _iter_fields(buf):
        if field_num == 1 and wire_type == 2:
            tool["name"] = val.decode("utf-8", errors="replace")
        elif field_num == 2 and wire_type == 2:
            tool["version"] = val.decode("utf-8", errors="replace")
        elif field_num == 3 and wire_type == 2:
            tool["arguments"].append(val.decode("utf-8", errors="replace"))
    return tool


def _decode_metadata(buf: bytes) -> dict[str, Any]:
    meta: dict[str, Any] = {"version": 0, "tool_info": {}, "project_root": ""}
    for field_num, wire_type, val in _iter_fields(buf):
        if field_num == 1 and wire_type == 0:
            meta["version"] = val
        elif field_num == 2 and wire_type == 2:
            meta["tool_info"] = _decode_tool_info(val)
        elif field_num == 3 and wire_type == 2:
            meta["project_root"] = val.decode("utf-8", errors="replace")
    return meta


def _decode_relationship(buf: bytes) -> dict[str, Any]:
    rel: dict[str, Any] = {
        "symbol": "",
        "is_reference": False,
        "is_implementation": False,
        "is_type_definition": False,
        "is_definition": False,
    }
    for field_num, wire_type, val in _iter_fields(buf):
        if field_num == 1 and wire_type == 2:
            rel["symbol"] = val.decode("utf-8", errors="replace")
        elif field_num == 2 and wire_type == 0:
            rel["is_reference"] = bool(val)
        elif field_num == 3 and wire_type == 0:
            rel["is_implementation"] = bool(val)
        elif field_num == 4 and wire_type == 0:
            rel["is_type_definition"] = bool(val)
        elif field_num == 5 and wire_type == 0:
            rel["is_definition"] = bool(val)
    return rel


def _decode_symbol_info(buf: bytes) -> dict[str, Any]:
    info: dict[str, Any] = {
        "symbol": "",
        "relationships": [],
        "kind": 0,
        "display_name": "",
        "enclosing_symbol": "",
    }
    for field_num, wire_type, val in _iter_fields(buf):
        if field_num == 1 and wire_type == 2:
            info["symbol"] = val.decode("utf-8", errors="replace")
        elif field_num == 4 and wire_type == 2:
            info["relationships"].append(_decode_relationship(val))
        elif field_num == 5 and wire_type == 0:
            info["kind"] = val
        elif field_num == 6 and wire_type == 2:
            info["display_name"] = val.decode("utf-8", errors="replace")
        elif field_num == 8 and wire_type == 2:
            info["enclosing_symbol"] = val.decode("utf-8", errors="replace")
    return info


def _decode_typed_range(buf: bytes, *, multi_line: bool) -> list[int]:
    """Decode SingleLineRange/MultiLineRange to the legacy 3- or 4-element list.

    proto3 omits zero fields, so an absent line or column means 0.
    """
    values = [0] * (4 if multi_line else 3)
    for field_num, wire_type, val in _iter_fields(buf):
        if wire_type == 0 and 1 <= field_num <= len(values):
            values[field_num - 1] = val
    return values


def _decode_occurrence(buf: bytes) -> dict[str, Any]:
    occ: dict[str, Any] = {
        "range": [],
        "symbol": "",
        "symbol_roles": 0,
        "enclosing_range": [],
    }
    for field_num, wire_type, val in _iter_fields(buf):
        if field_num == 1:
            if wire_type == 2:
                occ["range"].extend(_decode_packed_int32(val))
            elif wire_type == 0:
                occ["range"].append(val)
        elif field_num == 2 and wire_type == 2:
            occ["symbol"] = val.decode("utf-8", errors="replace")
        elif field_num == 3 and wire_type == 0:
            occ["symbol_roles"] = val
        elif field_num == 7:
            if wire_type == 2:
                occ["enclosing_range"].extend(_decode_packed_int32(val))
            elif wire_type == 0:
                occ["enclosing_range"].append(val)
        elif field_num in (8, 9) and wire_type == 2:
            occ["range"] = _decode_typed_range(val, multi_line=field_num == 9)
        elif field_num in (10, 11) and wire_type == 2:
            occ["enclosing_range"] = _decode_typed_range(val, multi_line=field_num == 11)
    return occ


def _decode_document(buf: bytes) -> dict[str, Any]:
    doc: dict[str, Any] = {
        "language": "",
        "relative_path": "",
        "occurrences": [],
        "symbols": [],
    }
    for field_num, wire_type, val in _iter_fields(buf):
        if field_num == 1 and wire_type == 2:
            doc["relative_path"] = val.decode("utf-8", errors="replace")
        elif field_num == 2 and wire_type == 2:
            doc["occurrences"].append(_decode_occurrence(val))
        elif field_num == 3 and wire_type == 2:
            doc["symbols"].append(_decode_symbol_info(val))
        elif field_num == 4 and wire_type == 2:
            doc["language"] = val.decode("utf-8", errors="replace")
    return doc


def decode_scip_binary(data: bytes) -> dict[str, Any]:
    """Decode a binary SCIP protobuf Index message into a plain dictionary."""
    index: dict[str, Any] = {"metadata": {}, "documents": [], "external_symbols": []}
    for field_num, wire_type, val in _iter_fields(data):
        if field_num == 1 and wire_type == 2:
            index["metadata"] = _decode_metadata(val)
        elif field_num == 2 and wire_type == 2:
            index["documents"].append(_decode_document(val))
        elif field_num == 3 and wire_type == 2:
            index["external_symbols"].append(_decode_symbol_info(val))
    return index


def load_scip_index(path: Path) -> dict[str, Any]:
    """Load a SCIP index from either binary `.scip` protobuf or `.json` dump."""
    raw = path.read_bytes()
    if path.suffix.lower() == ".json" or raw.lstrip().startswith(b"{"):
        try:
            parsed = json.loads(raw.decode("utf-8"))
        except (UnicodeDecodeError, json.JSONDecodeError) as exc:
            raise BenchError(f"invalid SCIP JSON index {path}: {exc}") from exc
        if not isinstance(parsed, dict) or "documents" not in parsed:
            raise BenchError(f"SCIP JSON index {path} missing 'documents'")
        return parsed
    return decode_scip_binary(raw)


# ---------------------------------------------------------------------------
# Normalization & compiler-verified caller extraction
# ---------------------------------------------------------------------------

def normalize_path(path: str) -> str:
    """Normalize a SCIP document path to a clean repository-relative POSIX path."""
    cleaned = path.replace("\\", "/").strip()
    while cleaned.startswith("./"):
        cleaned = cleaned[2:]
    cleaned = cleaned.lstrip("/")
    normalized = str(PurePosixPath(cleaned))
    if normalized in ("", ".") or normalized.startswith("../") or normalized == "..":
        raise BenchError(f"unsafe or empty SCIP relative path: {path!r}")
    return normalized


def normalize_symbol_name(scip_symbol: str, display_name: str = "") -> str:
    """Normalize a SCIP symbol descriptor to a short symbol identifier."""
    if display_name and display_name.strip():
        name = display_name.strip()
        # Strip trailing parens or generic params if present in display_name.
        name = re.sub(r"\(.*\)$", "", name).strip()
        if name:
            return name.rsplit("::", 1)[-1].rsplit(".", 1)[-1]
    if not scip_symbol or scip_symbol.startswith("local "):
        return ""
    # SCIP global symbols look like:
    #   <scheme> <manager> <pkg> <version> <descriptors>
    # Descriptors end with `.` (term), `().` (method), `#` (type), `/` (namespace).
    parts = scip_symbol.split(" ", 4)
    descriptor = parts[4] if len(parts) == 5 else scip_symbol
    # Unescape backticked identifiers and take the final descriptor segment.
    descriptor = descriptor.rstrip(".")
    descriptor = re.sub(r"\([^()]*\)$", "", descriptor)
    # Split on SCIP descriptor separators (`/`, `#`, `.`, `:`) outside backticks.
    tokens = [tok.strip("`") for tok in re.split(r"[/#.:]+", descriptor) if tok.strip("`")]
    return tokens[-1] if tokens else descriptor.strip("`")


def _expand_range(raw: list[int]) -> tuple[int, int, int, int] | None:
    """Convert a 3- or 4-element SCIP range to (start_line, start_col, end_line, end_col)."""
    if len(raw) == 3:
        return (raw[0], raw[1], raw[0], raw[2])
    if len(raw) >= 4:
        return (raw[0], raw[1], raw[2], raw[3])
    return None


def _pos_in_span(line: int, col: int, span: tuple[int, int, int, int]) -> bool:
    s_line, s_col, e_line, e_col = span
    if line < s_line or line > e_line:
        return False
    if line == s_line and col < s_col:
        return False
    if line == e_line and col > e_col:
        return False
    return True


def _span_size(span: tuple[int, int, int, int]) -> tuple[int, int]:
    return (span[2] - span[0], span[3] - span[1])


def _is_interface_kind(kind: Any) -> bool:
    return kind in INTERFACE_KINDS or kind in INTERFACE_KIND_NAMES


def _is_callable_kind(kind: Any, scip_symbol: str) -> bool:
    if kind in CALLABLE_KINDS or kind in CALLABLE_KIND_NAMES:
        return True
    # SCIP method/function descriptors end with `().` (or `(+1).` disambiguator).
    if re.search(r"\([^()]*\)\.$", scip_symbol):
        return True
    return False


_CALL_RE = re.compile(r"\s*(?:\?\.|!)?(?:(?:::)?<[^()]*>|\[[^()\]]*\])?\s*\(")


def _is_call_site(lines: list[str], span: tuple[int, int, int, int]) -> bool:
    """Whether the reference ending at `span` is followed by an argument list."""
    end_line, end_col = span[2], span[3]
    return end_line < len(lines) and _CALL_RE.match(lines[end_line], end_col) is not None


_FUNCTION_RE = re.compile(
    r"\b(?:def|func|fn|function)\s+([A-Za-z_]\w*)|\b(?:const|let|var)\s+([A-Za-z_]\w*)\b.*(?:=>|\bfunction\b)")


def _inside_undefined_function(
    lines: list[str], line: int, caller_line: int, defined: set[tuple[int, int]]
) -> bool:
    """Whether a function the index has no definition for encloses `line`, by indentation.

    An indexer may keep a nested function as an unnamed local, or define a name once
    that the source defines three times. Its calls would then be credited to the outer
    function, and a tool that names the real caller marked wrong.
    """
    def indent(text: str) -> int:
        return len(text) - len(text.lstrip())

    depth = indent(lines[line])
    for number in range(line - 1, caller_line, -1):
        text = lines[number]
        if not text.strip() or indent(text) >= depth:
            continue
        depth = indent(text)
        match = _FUNCTION_RE.search(text)
        if match and (number, match.start(match.lastindex)) not in defined:
            return True
    return False


def extract_caller_truth(
    scip_index: dict[str, Any],
    *,
    language: str = "",
    repository: dict[str, Any] | None = None,
    indexer: dict[str, Any] | None = None,
    source_root: Path | None = None,
) -> dict[str, Any]:
    """Extract normalized definitions and stratified direct caller edges from a SCIP index."""
    documents = scip_index.get("documents") or []
    symbol_info: dict[str, dict[str, Any]] = {}
    for ext in scip_index.get("external_symbols") or []:
        sym = ext.get("symbol")
        if sym:
            symbol_info[sym] = ext
    for doc in documents:
        for info in doc.get("symbols") or []:
            sym = info.get("symbol")
            if sym:
                symbol_info[sym] = info

    # Track interface/trait symbols via SCIP Relationship metadata and kinds.
    interface_symbols: set[str] = set()
    for sym, info in symbol_info.items():
        if _is_interface_kind(info.get("kind")):
            interface_symbols.add(sym)
        enclosing = info.get("enclosing_symbol") or ""
        if enclosing and _is_interface_kind((symbol_info.get(enclosing) or {}).get("kind")):
            interface_symbols.add(sym)
        for rel in info.get("relationships") or []:
            if rel.get("is_implementation"):
                interface_symbols.add(sym)
                target = rel.get("symbol")
                if target:
                    interface_symbols.add(target)

    # First pass: collect all in-repository definitions and their enclosing spans.
    # def_by_scip maps scip_symbol -> {"file": str, "symbol": str, "line": int, "scip_symbol": str, "callable": bool}
    def_by_scip: dict[str, dict[str, Any]] = {}
    doc_defs: list[tuple[str, str, list[dict[str, Any]], list[dict[str, Any]]]] = []

    for doc in documents:
        raw_path = doc.get("relative_path") or ""
        if not raw_path:
            continue
        rel_path = normalize_path(raw_path)
        doc_lang = (doc.get("language") or language or "").lower()
        occurrences = doc.get("occurrences") or []

        local_defs: list[dict[str, Any]] = []
        for occ in occurrences:
            roles = int(occ.get("symbol_roles") or 0)
            if not (roles & ROLE_DEFINITION) or (roles & ROLE_FORWARD_DEFINITION):
                continue
            scip_sym = occ.get("symbol") or ""
            if not scip_sym or scip_sym.startswith("local "):
                continue
            span = _expand_range(occ.get("range") or [])
            if span is None:
                continue
            info = symbol_info.get(scip_sym) or {}
            short_name = normalize_symbol_name(scip_sym, info.get("display_name") or "")
            if not short_name:
                continue
            enc_span = _expand_range(occ.get("enclosing_range") or [])
            callable_flag = _is_callable_kind(info.get("kind"), scip_sym)
            entry = {
                "file": rel_path,
                "symbol": short_name,
                "line": span[0] + 1,  # 1-indexed line number
                "scip_symbol": scip_sym,
                "range": span,
                "enclosing_range": enc_span,
                "callable": callable_flag,
                "language": doc_lang,
            }
            local_defs.append(entry)
            def_by_scip.setdefault(scip_sym, {
                "file": rel_path,
                "symbol": short_name,
                "line": span[0] + 1,
                "scip_symbol": scip_sym,
                "callable": callable_flag,
                "language": doc_lang,
            })

        # Fallback for definitions without explicit enclosing_range: extend until
        # the line before the next definition in the same file.
        local_defs.sort(key=lambda d: (d["range"][0], d["range"][1]))
        for idx, entry in enumerate(local_defs):
            if entry["enclosing_range"] is None:
                next_line = (
                    local_defs[idx + 1]["range"][0] - 1
                    if idx + 1 < len(local_defs)
                    else entry["range"][2] + 10_000
                )
                end_line = max(entry["range"][2], next_line)
                entry["enclosing_range"] = (entry["range"][0], entry["range"][1], end_line, 10_000)

        doc_defs.append((rel_path, doc_lang, local_defs, occurrences))

    # Count distinct definitions per normalized short symbol name for namesake classification.
    name_to_scip_symbols: dict[str, set[str]] = {}
    for scip_sym, meta in def_by_scip.items():
        name_to_scip_symbols.setdefault(meta["symbol"], set()).add(scip_sym)

    # Second pass: resolve direct caller -> callee edges from reference occurrences.
    seen_edges: set[tuple[str, str, int, str, str, int]] = set()
    edges: list[dict[str, Any]] = []
    # Callees referenced from outside any indexed callable: module level, or a body
    # the indexer gave no definition range (scip-python drops the implementation
    # behind @overload). Their caller lists are incomplete, so sampling skips them.
    unattributed: set[tuple[str, str, int]] = set()
    # SCIP marks references, not calls. A callee also passed as a value has no single
    # right answer to "who calls it", so sampling skips it too.
    value_referenced: set[tuple[str, str, int]] = set()

    for rel_path, doc_lang, local_defs, occurrences in doc_defs:
        source_lines = (
            (source_root / rel_path).read_text(encoding="utf-8", errors="replace").splitlines()
            if source_root is not None else None
        )
        callable_defs = [d for d in local_defs if d["callable"]]
        enclosing_pool = callable_defs
        defined_at = {d["range"][:2] for d in callable_defs}

        for occ in occurrences:
            roles = int(occ.get("symbol_roles") or 0)
            if (roles & ROLE_DEFINITION) or (roles & ROLE_IMPORT) or (roles & ROLE_FORWARD_DEFINITION):
                continue
            callee_scip = occ.get("symbol") or ""
            callee = def_by_scip.get(callee_scip)
            if callee is None:
                continue
            if not callee["callable"]:
                # A class, trait or type name in an annotation is not a call.
                continue
            occ_span = _expand_range(occ.get("range") or [])
            if occ_span is None:
                continue
            occ_line, occ_col = occ_span[0], occ_span[1]
            if source_lines is not None and not _is_call_site(source_lines, occ_span):
                value_referenced.add((callee["file"], callee["symbol"], callee["line"]))

            # Find innermost enclosing definition containing this call reference.
            enclosing = [
                d for d in enclosing_pool
                if _pos_in_span(occ_line, occ_col, d["enclosing_range"])
            ]
            if not enclosing:
                unattributed.add((callee["file"], callee["symbol"], callee["line"]))
                continue
            caller = min(enclosing, key=lambda d: _span_size(d["enclosing_range"]))
            if occ_span[:2] < caller["range"][:2] or (source_lines is not None and _inside_undefined_function(
                    source_lines, occ_line, caller["range"][0], defined_at)):
                # A decorator or attribute sits in the definition's span but runs
                # outside it, so tools rightly differ on who the caller is.
                unattributed.add((callee["file"], callee["symbol"], callee["line"]))
                continue
            if caller["scip_symbol"] == callee_scip:
                continue

            edge_key = (
                caller["file"], caller["symbol"], caller["line"],
                callee["file"], callee["symbol"], callee["line"],
            )
            if edge_key in seen_edges:
                continue
            seen_edges.add(edge_key)

            if callee_scip in interface_symbols:
                stratum = "interface"
            elif len(name_to_scip_symbols.get(callee["symbol"], ())) > 1:
                stratum = "namesake"
            else:
                stratum = "direct"

            edges.append({
                "caller": {
                    "file": caller["file"],
                    "symbol": caller["symbol"],
                    "line": caller["line"],
                    "scip_symbol": caller["scip_symbol"],
                },
                "callee": {
                    "file": callee["file"],
                    "symbol": callee["symbol"],
                    "line": callee["line"],
                    "scip_symbol": callee["scip_symbol"],
                },
                "stratum": stratum,
                "language": doc_lang or callee.get("language") or language,
            })

    edges.sort(key=lambda e: (
        e["callee"]["file"], e["callee"]["symbol"], e["callee"]["line"],
        e["caller"]["file"], e["caller"]["symbol"], e["caller"]["line"],
        e["stratum"],
    ))

    definitions = sorted(
        [[d["file"], d["symbol"], d["line"]] for d in def_by_scip.values()]
    )

    callers_by_symbol: dict[str, list[list[Any]]] = {}
    for edge in edges:
        callers_by_symbol.setdefault(edge["callee"]["symbol"], []).append(
            [edge["caller"]["file"], edge["caller"]["symbol"], edge["caller"]["line"]]
        )
    for rows in callers_by_symbol.values():
        rows.sort()

    strata_counts = {s: sum(1 for e in edges if e["stratum"] == s) for s in STRATA}

    return {
        "schema": SCHEMA_VERSION,
        "language": language,
        "repository": repository or {},
        "indexer": indexer or {},
        "counts": {
            "definitions": len(definitions),
            "edges": len(edges),
            "by_stratum": strata_counts,
        },
        "definitions": definitions,
        "edges": edges,
        "callers": dict(sorted(callers_by_symbol.items())),
        "unattributed_callees": sorted([list(row) for row in unattributed]),
        "value_referenced_callees": sorted([list(row) for row in value_referenced]),
        "indexed_files": sorted({row[0] for row in doc_defs}),
    }


_DECLARATION_RE = re.compile(
    r"\b(?:def|func|fn|function|class|struct|trait|interface|enum|type|const|let|var|static)\s+"
    r"(?:\([^)]*\)\s*)?(?:mut\s+)?([A-Za-z_]\w*)"
)


def declared_names(repo_root: Path) -> dict[str, int]:
    """Count textual declarations per name across tracked source files.

    A SCIP index leaves out nested functions and files outside the build, yet a
    peer asked for that bare name still finds two definitions.
    """
    counts: dict[str, int] = {}
    listed = run(["git", "ls-files"], cwd=repo_root).stdout.splitlines()
    for rel in listed:
        path = repo_root / rel
        if path.suffix in {".py", ".go", ".rs", ".ts", ".tsx", ".js", ".mjs", ".jsx"} and path.is_file():
            for match in _DECLARATION_RE.finditer(path.read_text(encoding="utf-8", errors="replace")):
                counts[match[1]] = counts.get(match[1], 0) + 1
    return counts


_LANGUAGE_SUFFIXES = {
    "python": {".py"}, "go": {".go"}, "rust": {".rs"},
    "typescript": {".ts", ".tsx", ".mts", ".cts", ".js", ".mjs", ".jsx"},
}
_COMMENT_RE = re.compile(r"\s*(?:#|//|/?\*)")


def unresolved_names(scip_index: dict[str, Any], repo_root: Path, language: str) -> set[str]:
    """Names of callables with a call in the source the indexer did not resolve.

    Either the index has nothing at the call (a file outside the build, an import it
    could not follow) or a symbol of this repository that nothing defines. The caller
    list of such a name is short, and a tool that finds the rest would be marked wrong.
    """
    defined, names, packages = set(), set(), set()
    uses: dict[str, dict[tuple[int, int], str]] = {}
    for doc in scip_index.get("documents") or []:
        placed = uses.setdefault(normalize_path(doc.get("relative_path") or ""), {})
        for occ in doc.get("occurrences") or []:
            symbol, span = occ.get("symbol") or "", _expand_range(occ.get("range") or [])
            if not symbol or symbol.startswith("local ") or span is None:
                continue
            placed[span[0], span[1]] = symbol
            if int(occ.get("symbol_roles") or 0) & ROLE_DEFINITION:
                defined.add(symbol)
                packages.add(tuple(symbol.split(" ")[:4]))
                if _is_callable_kind(None, symbol):
                    names.add(normalize_symbol_name(symbol, ""))

    unresolved = set()
    word = re.compile(r"[A-Za-z_]\w*")
    for rel in run(["git", "ls-files"], cwd=repo_root).stdout.splitlines():
        path = repo_root / rel
        if path.suffix not in _LANGUAGE_SUFFIXES[language] or not path.is_file():
            continue
        placed = uses.get(normalize_path(rel), {})
        for number, line in enumerate(path.read_text(encoding="utf-8", errors="replace").splitlines()):
            if _COMMENT_RE.match(line):
                continue
            declared_here = {m.start(1) for m in _DECLARATION_RE.finditer(line)}
            for match in word.finditer(line):
                if (match[0] not in names or match.start() in declared_here
                        or not _CALL_RE.match(line, match.end())):
                    continue
                symbol = placed.get((number, match.start()))
                if symbol is None or (symbol not in defined and tuple(symbol.split(" ")[:4]) in packages):
                    unresolved.add(match[0])
    return unresolved


def sample_callees(
    manifest: dict[str, Any],
    count: int,
    seed: str = "devmap-parity",
    declared: dict[str, int] | None = None,
) -> dict[str, Any]:
    """Reduce a truth manifest to `count` callees every tool can be asked for by bare name.

    Kept: callees whose short name is declared once in the repository, whose every
    reference is a call inside an indexed callable, and whose every call the indexer
    resolved. Order is a seeded hash, so the sample
    depends on neither tool output nor edge counts.
    """
    names: dict[str, int] = {}
    for _file, symbol, _line in manifest["definitions"]:
        names[symbol] = names.get(symbol, 0) + 1
    skip = {
        tuple(row)
        for key in ("unattributed_callees", "value_referenced_callees")
        for row in manifest.get(key) or []
    }
    unresolved = set(manifest.get("unresolved_names") or [])
    eligible: set[tuple[str, str, int]] = set()
    for edge in manifest["edges"]:
        callee = edge["callee"]
        key = (callee["file"], callee["symbol"], callee["line"])
        name = callee["symbol"]
        if (declared or {}).get(name, 0) > 1 or name in unresolved:
            continue
        if names.get(name) == 1 and key not in skip and re.fullmatch(r"(?!__)[A-Za-z_]\w*", name):
            eligible.add(key)
    ranked = sorted(eligible, key=lambda k: hashlib.sha256(f"{seed}:{k[0]}:{k[1]}".encode()).hexdigest())
    chosen = set(ranked[:count])
    edges = [
        edge for edge in manifest["edges"]
        if (edge["callee"]["file"], edge["callee"]["symbol"], edge["callee"]["line"]) in chosen
    ]
    callers: dict[str, list[list[Any]]] = {}
    for edge in edges:
        caller = edge["caller"]
        callers.setdefault(edge["callee"]["symbol"], []).append([caller["file"], caller["symbol"], caller["line"]])
    return {
        **manifest,
        "sampling": {"seed": seed, "requested": count, "eligible": len(eligible), "chosen": len(chosen)},
        "counts": {
            "definitions": len(manifest["definitions"]),
            "edges": len(edges),
            "by_stratum": {name: sum(1 for e in edges if e["stratum"] == name) for name in STRATA},
        },
        "definitions": sorted(list(row) for row in chosen),
        "edges": edges,
        "callers": dict(sorted(callers.items())),
        "unattributed_callees": [],
        "value_referenced_callees": [],
        "unresolved_names": [],
    }


def merge_manifests(manifests: list[dict[str, Any]]) -> dict[str, Any]:
    """Merge per-repository SCIP truth manifests into one deterministic multi-repo manifest."""
    all_defs: list[list[Any]] = []
    all_edges: list[dict[str, Any]] = []
    callers_by_symbol: dict[str, list[list[Any]]] = {}
    repositories: list[dict[str, Any]] = []
    indexers: list[dict[str, Any]] = []

    for item in manifests:
        repositories.append(item.get("repository") or {})
        indexers.append(item.get("indexer") or {})
        all_defs.extend(item.get("definitions") or [])
        for edge in item.get("edges") or []:
            all_edges.append(edge)
            callers_by_symbol.setdefault(edge["callee"]["symbol"], []).append(
                [edge["caller"]["file"], edge["caller"]["symbol"], edge["caller"]["line"]]
            )

    all_defs.sort()
    all_edges.sort(key=lambda e: (
        e["callee"]["file"], e["callee"]["symbol"], e["callee"]["line"],
        e["caller"]["file"], e["caller"]["symbol"], e["caller"]["line"],
        e["stratum"],
    ))
    for rows in callers_by_symbol.values():
        rows.sort()

    strata_counts = {s: sum(1 for e in all_edges if e["stratum"] == s) for s in STRATA}
    return {
        "schema": SCHEMA_VERSION,
        "repositories": repositories,
        "indexers": indexers,
        "counts": {
            "definitions": len(all_defs),
            "edges": len(all_edges),
            "by_stratum": strata_counts,
        },
        "definitions": all_defs,
        "edges": all_edges,
        "callers": dict(sorted(callers_by_symbol.items())),
    }


def write_truth_manifest(manifest: dict[str, Any], out_path: Path, repo_root: Path | None = None) -> Path:
    """Write deterministic JSON manifest, refusing paths inside the indexed repository tree."""
    resolved_out = out_path.resolve()
    if repo_root is not None:
        resolved_repo = repo_root.resolve()
        try:
            resolved_out.relative_to(resolved_repo)
        except ValueError:
            pass
        else:
            raise BenchError(
                f"SCIP truth manifest must be stored outside the indexed repository tree: "
                f"{resolved_out} is inside {resolved_repo}"
            )
    resolved_out.parent.mkdir(parents=True, exist_ok=True)
    resolved_out.write_text(json.dumps(manifest, indent=2, sort_keys=False, ensure_ascii=False) + "\n")
    return resolved_out


def build_indexer_argv(language: str, binary: str, output_path: Path) -> list[str]:
    spec = PINNED_INDEXERS.get(language)
    if spec is None:
        raise BenchError(f"unsupported SCIP language: {language!r}")
    return [
        token.format(binary=binary, output=str(output_path))
        for token in spec["argv_template"]
    ]


def generate_repo_oracle(
    repo_spec: dict[str, Any],
    indexer_spec: dict[str, Any],
    work_dir: Path,
    out_path: Path,
) -> dict[str, Any]:
    """Clone a pinned repository, verify indexer SHA-256, run SCIP indexer, and write manifest."""
    language = repo_spec["language"].lower()
    if language not in PINNED_INDEXERS:
        raise BenchError(f"unsupported SCIP language: {language!r}")

    binary_path = Path(indexer_spec["binary"])
    expected_sha = resolve_pinned_sha256(language, indexer_spec)
    verified_sha = verify_binary_sha256(binary_path, expected_sha)

    repo_dir = work_dir / f"{repo_spec['name']}-repo"
    repo_dir.parent.mkdir(parents=True, exist_ok=True)
    source = repo_spec.get("path") or repo_spec.get("url")
    if not source:
        raise BenchError(f"repository {repo_spec['name']} missing 'path' or 'url'")
    actual_commit = clone_pinned_repo(source, repo_spec["commit"], repo_dir)

    scip_out = work_dir / f"{repo_spec['name']}.scip"
    argv = build_indexer_argv(language, str(binary_path.resolve()), scip_out) + list(repo_spec.get("indexer_args") or [])
    if repo_spec.get("python_path"):
        # scip-python names a package after the path it was imported from.
        argv = ["env", f"PYTHONPATH={repo_dir / repo_spec['python_path']}", *argv]
    run(argv, cwd=repo_dir)
    if not scip_out.is_file():
        raise BenchError(f"SCIP indexer did not produce expected index file: {scip_out}")

    scip_index = load_scip_index(scip_out)
    manifest = extract_caller_truth(
        scip_index,
        language=language,
        repository={
            "name": repo_spec["name"],
            "language": language,
            "source": source,
            "commit": actual_commit,
        },
        indexer={
            "name": indexer_spec.get("name") or PINNED_INDEXERS[language]["name"],
            "version": indexer_spec.get("version") or PINNED_INDEXERS[language]["version"],
            "binary": str(binary_path.resolve()),
            "sha256": verified_sha,
        },
        source_root=repo_dir,
    )
    if repo_spec.get("sample_callees"):
        manifest["unresolved_names"] = sorted(unresolved_names(scip_index, repo_dir, language))
        manifest = sample_callees(manifest, int(repo_spec["sample_callees"]), declared=declared_names(repo_dir))
    write_truth_manifest(manifest, out_path, repo_root=repo_dir)
    return manifest


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--config", type=Path, help="JSON config with pinned indexers and repositories")
    parser.add_argument("--from-scip", type=Path, help="Parse an existing .scip or .scip.json index directly")
    parser.add_argument("--language", default="", help="Language label when using --from-scip")
    parser.add_argument("--repo-root", type=Path, help="Optional indexed repo root for out-of-tree guard")
    parser.add_argument("--out", type=Path, required=True, help="Output JSON truth manifest path (must be outside repo)")
    args = parser.parse_args(argv)

    if bool(args.config) == bool(args.from_scip):
        parser.error("specify exactly one of --config or --from-scip")

    if args.from_scip:
        scip_index = load_scip_index(args.from_scip)
        manifest = extract_caller_truth(scip_index, language=args.language.lower())
        write_truth_manifest(manifest, args.out, repo_root=args.repo_root)
        return 0

    config = json.loads(args.config.read_text())
    indexers = config.get("indexers") or {}
    repositories = config.get("repositories") or []
    if not repositories:
        raise BenchError("oracle config must specify at least one repository")

    manifests: list[dict[str, Any]] = []
    with tempfile.TemporaryDirectory(prefix="scip-oracle-") as tmp:
        work_dir = Path(tmp)
        for repo_spec in repositories:
            lang = repo_spec["language"].lower()
            if lang not in indexers:
                raise BenchError(f"oracle config missing pinned indexer entry for language {lang!r}")
            per_repo_out = args.out.parent / f"{args.out.stem}.{repo_spec['name']}.json"
            manifests.append(generate_repo_oracle(repo_spec, indexers[lang], work_dir, per_repo_out))

    combined = manifests[0] if len(manifests) == 1 else merge_manifests(manifests)
    write_truth_manifest(combined, args.out, repo_root=args.repo_root)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
