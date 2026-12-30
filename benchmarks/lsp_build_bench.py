#!/usr/bin/env python3
"""Offline benchmark comparing `devmap build` vs `devmap build --lsp` across
`rust/testdata/accuracy/` using local language servers.

Zero paid API or network model calls are made. Each accuracy fixture containing
an `edges.tsv` ground-truth table is copied into an isolated temporary directory
so language servers and DevMap never mutate tracked fixtures.

Metrics reported per fixture and in aggregate:
  - Precision and recall against `edges.tsv` (baseline vs `--lsp`)
  - Recall specifically on sites left unresolved by the baseline
  - Precision of newly added `LanguageServer` / `LanguageServerDispatch` edges
  - Median wall-clock time (ms) and peak RSS (MiB) across rounds
  - Did-not-run counts and per-server / skipped-language accounting

Usage:
    python3 benchmarks/lsp_build_bench.py \
        --devmap rust/target/release/devmap \
        --accuracy-dir rust/testdata/accuracy \
        --rounds 3 \
        --out benchmarks/results/lsp-accuracy
"""
from __future__ import annotations

import argparse
from dataclasses import dataclass
import json
import os
from pathlib import Path
import platform
import shutil
import sqlite3
import statistics
import subprocess
import sys
import tempfile
import time

HIGH_CONFIDENCE = 0.9
NON_USE_EDGE_KINDS = frozenset({"Contains", "MemberOf", "Imports", "Defines"})
LSP_RESOLUTIONS = frozenset({"LanguageServer", "LanguageServerDispatch"})


@dataclass(frozen=True)
class TruthRow:
    fixture: str
    row_id: str
    construct: str
    caller: str
    callee_alts: tuple[tuple[str, ...], ...]
    kind: str
    level: str
    ledger_names: tuple[str, ...]
    note: str


@dataclass(frozen=True)
class EdgeRecord:
    source: str
    target: str
    kind: str
    confidence: float
    resolution: str


def bare_name(symbol: str) -> str:
    tail = symbol.rsplit("::", 1)[-1]
    return tail.rsplit(".", 1)[-1]


def parse_edges_tsv(path: Path, fixture: str) -> list[TruthRow]:
    rows: list[TruthRow] = []
    for raw in path.read_text(encoding="utf-8").splitlines():
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        parts = raw.split("\t")
        if len(parts) < 6:
            continue
        row_id, construct, caller, callee_raw, kind, level = [p.strip() for p in parts[:6]]
        ledger_raw = parts[6].strip() if len(parts) > 6 else ""
        note = parts[7].strip() if len(parts) > 7 else ""
        alts: list[tuple[str, ...]] = []
        for alt in callee_raw.split("|"):
            alt = alt.strip()
            if not alt:
                continue
            # Support both `&` and `+` conjunctions used in edges.tsv files.
            conj = [c.strip() for c in alt.replace("+", "&").split("&") if c.strip()]
            if conj:
                alts.append(tuple(conj))
        ledger_names = tuple(n.strip() for n in ledger_raw.split("|") if n.strip())
        rows.append(
            TruthRow(
                fixture=fixture,
                row_id=row_id,
                construct=construct,
                caller=caller,
                callee_alts=tuple(alts),
                kind=kind,
                level=level,
                ledger_names=ledger_names,
                note=note,
            )
        )
    return rows


def load_store_graph(db_path: Path) -> tuple[list[EdgeRecord], int]:
    conn = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True)
    try:
        edges = [
            EdgeRecord(
                source=row[0],
                target=row[1],
                kind=row[2],
                confidence=float(row[3]),
                resolution=row[4],
            )
            for row in conn.execute(
                "SELECT source_symbol, target_symbol, edge_kind, confidence, resolution "
                "FROM edge_rows WHERE valid_to IS NULL"
            )
        ]
        unresolved_count = int(
            conn.execute(
                "SELECT COUNT(*) FROM unresolved_rows WHERE valid_to IS NULL"
            ).fetchone()[0]
        )
        return edges, unresolved_count
    finally:
        conn.close()


def _is_use_edge(edge: EdgeRecord) -> bool:
    return edge.kind not in NON_USE_EDGE_KINDS


def _row_satisfied(row: TruthRow, by_caller: dict[str, list[EdgeRecord]]) -> bool:
    caller_edges = by_caller.get(row.caller, [])
    if row.kind == "route":
        targets = {e.target for e in caller_edges if e.kind == "HandlesRoute"}
    elif row.kind == "import":
        targets = {e.target for e in caller_edges if e.kind == "Imports"}
    else:
        targets = {e.target for e in caller_edges if _is_use_edge(e)}
    return any(all(sym in targets for sym in alt) for alt in row.callee_alts)


def score_edges_against_truth(
    rows: list[TruthRow],
    edges: list[EdgeRecord],
) -> dict:
    by_caller: dict[str, list[EdgeRecord]] = {}
    for e in edges:
        by_caller.setdefault(e.source, []).append(e)

    expected_rows = [r for r in rows if r.kind in ("edge", "route")]
    must_rows = [r for r in expected_rows if r.level == "must"]
    forbid_rows = [r for r in rows if r.kind in ("forbid", "forbid_any_tier", "external")]

    expected_found_ids: set[str] = set()
    must_found = 0
    for row in expected_rows:
        if _row_satisfied(row, by_caller):
            expected_found_ids.add(row.row_id)
            if row.level == "must":
                must_found += 1

    # Precision check: forbidden edges + wrong-namesake HIGH edges on labelled callers.
    accepted_by_caller_bare: dict[tuple[str, str], set[str]] = {}
    for row in expected_rows:
        for alt in row.callee_alts:
            for sym in alt:
                key = (row.caller, bare_name(sym))
                accepted_by_caller_bare.setdefault(key, set()).add(sym)

    # Every forbidden edge at any tier, and the HIGH ones among them: precision is
    # over HIGH edges, so only those may count against it.
    false_positive_edges: set[tuple[str, str, str]] = set()
    high_false_positives: set[tuple[str, str, str]] = set()
    fp_detail_map: dict[tuple[str, str, str, str], dict] = {}
    lower_tier_detail_map: dict[tuple[str, str, str, str], dict] = {}

    def charge(edge: EdgeRecord, rule_kind: str, row_id: str | None = None) -> None:
        key = (edge.source, edge.target, edge.resolution)
        false_positive_edges.add(key)
        is_high = edge.confidence >= HIGH_CONFIDENCE
        detail_key = (edge.source, edge.target, edge.resolution, rule_kind)
        record = {
            "source": edge.source,
            "target": edge.target,
            "edge_kind": edge.kind,
            "confidence": round(edge.confidence, 4),
            "resolution": edge.resolution,
            "rule_kind": rule_kind,
            "row_id": row_id,
            "is_lsp": edge.resolution in LSP_RESOLUTIONS,
        }
        if is_high:
            high_false_positives.add(key)
            prev = fp_detail_map.get(detail_key)
            if prev is None or record["confidence"] > prev["confidence"]:
                fp_detail_map[detail_key] = record
        else:
            prev = lower_tier_detail_map.get(detail_key)
            if prev is None or record["confidence"] > prev["confidence"]:
                lower_tier_detail_map[detail_key] = record

    for row in forbid_rows:
        caller_edges = by_caller.get(row.caller, [])
        forbidden_targets = {sym for alt in row.callee_alts for sym in alt}
        forbidden_bares = {bare_name(sym) for sym in forbidden_targets}
        for e in caller_edges:
            if row.kind == "forbid":
                if e.confidence >= HIGH_CONFIDENCE and e.target in forbidden_targets:
                    charge(e, "forbid", row.row_id)
            elif row.kind == "forbid_any_tier":
                if _is_use_edge(e) and e.target in forbidden_targets:
                    charge(e, "forbid_any_tier", row.row_id)
            elif row.kind == "external":
                if _is_use_edge(e) and bare_name(e.target) in forbidden_bares:
                    charge(e, "external", row.row_id)

    for (caller, bname), accepted in accepted_by_caller_bare.items():
        for e in by_caller.get(caller, []):
            if _is_use_edge(e) and e.confidence >= HIGH_CONFIDENCE:
                if bare_name(e.target) == bname and e.target not in accepted:
                    charge(e, "wrong_namesake", None)

    # Count judged HIGH use edges from labelled callers.
    labelled_callers = {r.caller for r in rows}
    judged_high_edges = [
        e
        for e in edges
        if e.source in labelled_callers and _is_use_edge(e) and e.confidence >= HIGH_CONFIDENCE
    ]
    fp_high_count = len(high_false_positives)
    tp_high_count = max(0, len(judged_high_edges) - fp_high_count)
    precision = (
        tp_high_count / (tp_high_count + fp_high_count)
        if (tp_high_count + fp_high_count) > 0
        else None
    )

    lsp_edges = [e for e in edges if e.resolution in LSP_RESOLUTIONS]
    lsp_judged = [e for e in lsp_edges if e.source in labelled_callers]
    lsp_fp = [
        (e.source, e.target, e.resolution)
        for e in lsp_edges
        if (e.source, e.target, e.resolution) in false_positive_edges
    ]
    lsp_precision = (
        (len(lsp_judged) - len(lsp_fp)) / len(lsp_judged) if lsp_judged else None
    )

    false_positive_details = sorted(
        fp_detail_map.values(),
        key=lambda r: (r["source"], r["target"], r["resolution"], r["rule_kind"]),
    )
    lower_tier_violation_details = sorted(
        (
            r
            for k, r in lower_tier_detail_map.items()
            if (r["source"], r["target"], r["resolution"]) not in high_false_positives
        ),
        key=lambda r: (r["source"], r["target"], r["resolution"], r["rule_kind"]),
    )

    return {
        "expected_total": len(expected_rows),
        "expected_found": len(expected_found_ids),
        "expected_found_ids": sorted(expected_found_ids),
        "expected_recall": (
            len(expected_found_ids) / len(expected_rows) if expected_rows else None
        ),
        "must_total": len(must_rows),
        "must_found": must_found,
        "must_recall": must_found / len(must_rows) if must_rows else None,
        "judged_high_edges": len(judged_high_edges),
        "false_positives": fp_high_count,
        "lower_tier_violations": len(false_positive_edges - high_false_positives),
        "false_positive_details": false_positive_details,
        "lower_tier_violation_details": lower_tier_violation_details,
        "precision": precision,
        "lsp_edges_total": len(lsp_edges),
        "lsp_edges_judged": len(lsp_judged),
        "lsp_false_positives": len(lsp_fp),
        "lsp_precision": lsp_precision,
    }


def run_build_with_rss(
    devmap_bin: Path,
    fixture_src: Path,
    use_lsp: bool,
    lsp_timeout: int,
    keep_db: Path | None = None,
) -> dict:
    """Run `devmap build` and measure exact per-invocation wall time and peak RSS
    using `os.wait4` (`ru_maxrss`)."""
    with tempfile.TemporaryDirectory(prefix="devmap-lsp-bench-") as td:
        td_path = Path(td)
        work_copy = td_path / fixture_src.name
        shutil.copytree(fixture_src, work_copy)
        db_path = keep_db if keep_db is not None else (td_path / "devmap.sqlite")
        if db_path.exists():
            db_path.unlink()

        cmd = [
            str(devmap_bin),
            "--db",
            str(db_path),
            "--json",
            "--progress",
            "never",
            "build",
            "--full",
        ]
        if use_lsp:
            cmd.extend(["--lsp", "--lsp-timeout", str(lsp_timeout)])
        cmd.append(str(work_copy))

        stdout_file = td_path / "stdout.json"
        stderr_file = td_path / "stderr.txt"
        with stdout_file.open("wb") as out_f, stderr_file.open("wb") as err_f:
            start = time.perf_counter()
            proc = subprocess.Popen(cmd, stdout=out_f, stderr=err_f)
            _, status, rusage = os.wait4(proc.pid, 0)
            wall_ms = (time.perf_counter() - start) * 1000.0
            proc.returncode = os.waitstatus_to_exitcode(status)

        stdout_text = stdout_file.read_text(encoding="utf-8", errors="replace")
        stderr_text = stderr_file.read_text(encoding="utf-8", errors="replace")
        if proc.returncode != 0:
            raise RuntimeError(
                f"devmap build failed (rc={proc.returncode}, lsp={use_lsp}, fixture={fixture_src.name}): {stderr_text[-1000:]}"
            )
        # Linux ru_maxrss is KiB; macOS is bytes.
        rss_divisor = (1024.0 * 1024.0) if sys.platform == "darwin" else 1024.0
        peak_rss_mb = rusage.ru_maxrss / rss_divisor
        payload = json.loads(stdout_text.splitlines()[0])
        return {
            "wall_ms": wall_ms,
            "peak_rss_mb": peak_rss_mb,
            "payload": payload,
        }


def detect_local_servers() -> dict[str, str | None]:
    servers = [
        "rust-analyzer",
        "gopls",
        "pyright",
        "typescript-language-server",
        "clangd",
        "jdtls",
        "kotlin-language-server",
        "csharp-ls",
        "ruby-lsp",
        "sourcekit-lsp",
    ]
    return {name: shutil.which(name) for name in servers}


def git_head_sha(repo_root: Path) -> str:
    res = subprocess.run(
        ["git", "-C", str(repo_root), "rev-parse", "HEAD"],
        capture_output=True,
        text=True,
    )
    return res.stdout.strip() if res.returncode == 0 else "unknown"


def benchmark_fixture(
    devmap_bin: Path,
    fixture_dir: Path,
    rounds: int,
    lsp_timeout: int,
) -> dict:
    fixture_name = fixture_dir.name
    truth_rows = parse_edges_tsv(fixture_dir / "edges.tsv", fixture_name)

    base_walls: list[float] = []
    base_rss: list[float] = []
    lsp_walls: list[float] = []
    lsp_rss: list[float] = []
    last_lsp_payload: dict | None = None

    with tempfile.TemporaryDirectory(prefix=f"devmap-lsp-score-{fixture_name}-") as score_td:
        base_db = Path(score_td) / "base.sqlite"
        lsp_db = Path(score_td) / "lsp.sqlite"

        for r in range(rounds):
            keep = r == rounds - 1
            order = ("base", "lsp") if r % 2 == 0 else ("lsp", "base")
            for arm in order:
                if arm == "base":
                    res = run_build_with_rss(
                        devmap_bin,
                        fixture_dir,
                        use_lsp=False,
                        lsp_timeout=lsp_timeout,
                        keep_db=base_db if keep else None,
                    )
                    base_walls.append(res["wall_ms"])
                    base_rss.append(res["peak_rss_mb"])
                else:
                    res = run_build_with_rss(
                        devmap_bin,
                        fixture_dir,
                        use_lsp=True,
                        lsp_timeout=lsp_timeout,
                        keep_db=lsp_db if keep else None,
                    )
                    lsp_walls.append(res["wall_ms"])
                    lsp_rss.append(res["peak_rss_mb"])
                    last_lsp_payload = res["payload"]

        base_edges, base_unresolved = load_store_graph(base_db)
        lsp_edges, lsp_unresolved = load_store_graph(lsp_db)

    base_score = score_edges_against_truth(truth_rows, base_edges)
    lsp_score = score_edges_against_truth(truth_rows, lsp_edges)

    base_found_set = set(base_score["expected_found_ids"])
    lsp_found_set = set(lsp_score["expected_found_ids"])
    expected_ids = {r.row_id for r in truth_rows if r.kind in ("edge", "route")}
    base_missed = expected_ids - base_found_set
    newly_resolved_expected = sorted(base_missed & lsp_found_set)
    regressed_expected = sorted(base_found_set - lsp_found_set)

    lsp_report = (last_lsp_payload or {}).get("lsp") or {}
    servers = lsp_report.get("servers") or []
    skipped_languages = lsp_report.get("skipped_languages") or []
    did_not_run_servers = [s for s in servers if not s.get("ran") or s.get("did_not_run")]
    ran_servers = [s for s in servers if s.get("ran") and not s.get("did_not_run")]

    return {
        "fixture": fixture_name,
        "rounds": rounds,
        "baseline": {
            "median_wall_ms": round(statistics.median(base_walls), 2),
            "median_rss_mb": round(statistics.median(base_rss), 2),
            "unresolved_ledger_rows": base_unresolved,
            "precision": base_score["precision"],
            "expected_found": base_score["expected_found"],
            "expected_total": base_score["expected_total"],
            "expected_recall": base_score["expected_recall"],
            "must_found": base_score["must_found"],
            "must_total": base_score["must_total"],
            "must_recall": base_score["must_recall"],
            "false_positives": base_score["false_positives"],
            "lower_tier_violations": base_score["lower_tier_violations"],
            "false_positive_details": base_score["false_positive_details"],
            "lower_tier_violation_details": base_score["lower_tier_violation_details"],
            "judged_high_edges": base_score["judged_high_edges"],
        },
        "lsp": {
            "median_wall_ms": round(statistics.median(lsp_walls), 2),
            "median_rss_mb": round(statistics.median(lsp_rss), 2),
            "unresolved_ledger_rows": lsp_unresolved,
            "precision": lsp_score["precision"],
            "expected_found": lsp_score["expected_found"],
            "expected_total": lsp_score["expected_total"],
            "expected_recall": lsp_score["expected_recall"],
            "must_found": lsp_score["must_found"],
            "must_total": lsp_score["must_total"],
            "must_recall": lsp_score["must_recall"],
            "false_positives": lsp_score["false_positives"],
            "lower_tier_violations": lsp_score["lower_tier_violations"],
            "false_positive_details": lsp_score["false_positive_details"],
            "lower_tier_violation_details": lsp_score["lower_tier_violation_details"],
            "judged_high_edges": lsp_score["judged_high_edges"],
            "lsp_edges_added": int(lsp_report.get("edges_added", 0)),
            "lsp_sites_resolved": int(lsp_report.get("sites_resolved", 0)),
            "lsp_sites_left_unresolved": int(lsp_report.get("sites_left_unresolved", 0)),
            "lsp_edges_judged": lsp_score["lsp_edges_judged"],
            "lsp_false_positives": lsp_score["lsp_false_positives"],
            "lsp_precision": lsp_score["lsp_precision"],
            "servers_ran": len(ran_servers),
            "servers_did_not_run": len(did_not_run_servers),
            "skipped_languages_count": len(skipped_languages),
            "did_not_run_total": len(did_not_run_servers) + len(skipped_languages),
            "servers": [
                {
                    "binary": s.get("binary"),
                    "version": s.get("version"),
                    "ran": bool(s.get("ran")),
                    "did_not_run": s.get("did_not_run"),
                    "edges_added": int(s.get("edges_added", 0)),
                    "files_considered": int(s.get("files_considered", 0)),
                    "files_finished": int(s.get("files_finished", 0)),
                }
                for s in servers
            ],
            "skipped_languages": skipped_languages,
        },
        "delta": {
            "baseline_missed_expected": len(base_missed),
            "newly_resolved_expected_count": len(newly_resolved_expected),
            "newly_resolved_expected_ids": newly_resolved_expected,
            "regressed_expected_ids": regressed_expected,
            "unresolved_expected_recall": (
                len(newly_resolved_expected) / len(base_missed) if base_missed else None
            ),
            "wall_ms_delta": round(
                statistics.median(lsp_walls) - statistics.median(base_walls), 2
            ),
            "wall_ratio": round(
                statistics.median(lsp_walls) / max(statistics.median(base_walls), 1e-6), 3
            ),
            "rss_mb_delta": round(
                statistics.median(lsp_rss) - statistics.median(base_rss), 2
            ),
        },
    }


def aggregate_results(fixtures: list[dict]) -> dict:
    base_tp = sum(
        f["baseline"]["judged_high_edges"] - f["baseline"]["false_positives"] for f in fixtures
    )
    base_fp = sum(f["baseline"]["false_positives"] for f in fixtures)
    lsp_tp = sum(
        f["lsp"]["judged_high_edges"] - f["lsp"]["false_positives"] for f in fixtures
    )
    lsp_fp = sum(f["lsp"]["false_positives"] for f in fixtures)

    base_exp_found = sum(f["baseline"]["expected_found"] for f in fixtures)
    base_exp_total = sum(f["baseline"]["expected_total"] for f in fixtures)
    lsp_exp_found = sum(f["lsp"]["expected_found"] for f in fixtures)

    base_missed_total = sum(f["delta"]["baseline_missed_expected"] for f in fixtures)
    newly_resolved_total = sum(f["delta"]["newly_resolved_expected_count"] for f in fixtures)

    lsp_edges_added = sum(f["lsp"]["lsp_edges_added"] for f in fixtures)
    lsp_sites_resolved = sum(f["lsp"]["lsp_sites_resolved"] for f in fixtures)
    lsp_sites_left = sum(f["lsp"]["lsp_sites_left_unresolved"] for f in fixtures)
    lsp_judged = sum(f["lsp"]["lsp_edges_judged"] for f in fixtures)
    lsp_new_fp = sum(f["lsp"]["lsp_false_positives"] for f in fixtures)

    servers_ran = sum(f["lsp"]["servers_ran"] for f in fixtures)
    servers_dnr = sum(f["lsp"]["servers_did_not_run"] for f in fixtures)
    skipped_langs = sum(f["lsp"]["skipped_languages_count"] for f in fixtures)

    active_fixtures = [f for f in fixtures if f["lsp"]["servers_ran"] > 0]
    active_missed = sum(f["delta"]["baseline_missed_expected"] for f in active_fixtures)
    active_newly_resolved = sum(
        f["delta"]["newly_resolved_expected_count"] for f in active_fixtures
    )

    return {
        "fixtures_evaluated": len(fixtures),
        "fixtures_with_lsp_server_ran": len(active_fixtures),
        "baseline_precision": base_tp / (base_tp + base_fp) if (base_tp + base_fp) else None,
        "lsp_precision": lsp_tp / (lsp_tp + lsp_fp) if (lsp_tp + lsp_fp) else None,
        "lsp_added_edge_precision": (
            (lsp_judged - lsp_new_fp) / lsp_judged if lsp_judged else None
        ),
        "baseline_expected_recall": (
            base_exp_found / base_exp_total if base_exp_total else None
        ),
        "lsp_expected_recall": lsp_exp_found / base_exp_total if base_exp_total else None,
        "baseline_missed_expected": base_missed_total,
        "newly_resolved_expected": newly_resolved_total,
        "unresolved_expected_recall_all_fixtures": (
            newly_resolved_total / base_missed_total if base_missed_total else None
        ),
        "unresolved_expected_recall_active_lsp_fixtures": (
            active_newly_resolved / active_missed if active_missed else None
        ),
        "lsp_edges_added_total": lsp_edges_added,
        "lsp_sites_resolved_total": lsp_sites_resolved,
        "lsp_sites_left_unresolved_total": lsp_sites_left,
        "lsp_site_resolution_rate_all": (
            lsp_sites_resolved / (lsp_sites_resolved + lsp_sites_left)
            if (lsp_sites_resolved + lsp_sites_left)
            else None
        ),
        "servers_ran_total": servers_ran,
        "servers_did_not_run_total": servers_dnr,
        "skipped_languages_total": skipped_langs,
        "did_not_run_total": servers_dnr + skipped_langs,
        "median_wall_ms_baseline": round(
            statistics.median(f["baseline"]["median_wall_ms"] for f in fixtures), 2
        ),
        "median_wall_ms_lsp": round(
            statistics.median(f["lsp"]["median_wall_ms"] for f in fixtures), 2
        ),
        "median_wall_ms_active_lsp_baseline": (
            round(statistics.median(f["baseline"]["median_wall_ms"] for f in active_fixtures), 2)
            if active_fixtures
            else None
        ),
        "median_wall_ms_active_lsp": (
            round(statistics.median(f["lsp"]["median_wall_ms"] for f in active_fixtures), 2)
            if active_fixtures
            else None
        ),
        "median_rss_mb_baseline": round(
            statistics.median(f["baseline"]["median_rss_mb"] for f in fixtures), 2
        ),
        "median_rss_mb_lsp": round(
            statistics.median(f["lsp"]["median_rss_mb"] for f in fixtures), 2
        ),
        "max_rss_mb_active_lsp": (
            round(max(f["lsp"]["median_rss_mb"] for f in active_fixtures), 2)
            if active_fixtures
            else None
        ),
    }


def _fmt_pct(val: float | None) -> str:
    return "n/a" if val is None else f"{val * 100:.2f}%"


def _fmt_measure(val: float | None, unit: str) -> str:
    # None when no fixture had a server run: did-not-run, not a zero.
    return "n/a" if val is None else f"{val} {unit}"


def render_markdown_report(summary: dict) -> str:
    agg = summary["aggregate"]
    lines = [
        "# Offline `devmap build` vs `devmap build --lsp` Accuracy Benchmark",
        "",
        f"- **Commit**: `{summary['git_head']}`",
        f"- **Platform**: `{summary['platform']}`",
        f"- **Rounds per arm**: `{summary['rounds']}` (interleaved AB/BA, cold `--full` builds)",
        f"- **Local language servers on PATH**: {', '.join(f'`{k}`' for k, v in summary['local_servers'].items() if v) or 'none'}",
        f"- **Unavailable servers (exercising did-not-run)**: {', '.join(f'`{k}`' for k, v in summary['local_servers'].items() if not v)}",
        "",
        "## Aggregate Summary",
        "",
        "| Metric | Tree-sitter baseline | `--lsp` | Delta / Notes |",
        "|---|---:|---:|---|",
        f"| Fixtures evaluated | {agg['fixtures_evaluated']} | {agg['fixtures_evaluated']} | {agg['fixtures_with_lsp_server_ran']} fixture(s) had a local LSP server run |",
        f"| Edge precision (`edges.tsv` HIGH judged) | {_fmt_pct(agg['baseline_precision'])} | {_fmt_pct(agg['lsp_precision'])} | LSP-added judged precision: {_fmt_pct(agg['lsp_added_edge_precision'])} |",
        f"| Overall expected edge recall | {_fmt_pct(agg['baseline_expected_recall'])} | {_fmt_pct(agg['lsp_expected_recall'])} | +{agg['newly_resolved_expected']} newly resolved expected edge(s) |",
        f"| Recall on baseline-missed expected edges (all fixtures) | 0.00% | {_fmt_pct(agg['unresolved_expected_recall_all_fixtures'])} | {agg['newly_resolved_expected']}/{agg['baseline_missed_expected']} |",
        f"| Recall on baseline-missed expected edges (active-LSP fixtures) | 0.00% | {_fmt_pct(agg['unresolved_expected_recall_active_lsp_fixtures'])} | Active local servers only |",
        f"| LSP sites resolved / left unresolved | — | {agg['lsp_sites_resolved_total']} / {agg['lsp_sites_left_unresolved_total']} | {agg['lsp_edges_added_total']} `LanguageServer` edges added |",
        f"| Median build wall time (all fixtures) | {agg['median_wall_ms_baseline']:.2f} ms | {agg['median_wall_ms_lsp']:.2f} ms | Active-LSP median: {_fmt_measure(agg['median_wall_ms_active_lsp_baseline'], 'ms')} -> {_fmt_measure(agg['median_wall_ms_active_lsp'], 'ms')} |",
        f"| Median peak RSS (all fixtures) | {agg['median_rss_mb_baseline']:.2f} MiB | {agg['median_rss_mb_lsp']:.2f} MiB | Max active-LSP peak RSS: {_fmt_measure(agg['max_rss_mb_active_lsp'], 'MiB')} |",
        f"| Did-not-run count (servers + skipped languages) | — | {agg['did_not_run_total']} | {agg['servers_ran_total']} ran, {agg['servers_did_not_run_total']} server did-not-run, {agg['skipped_languages_total']} skipped languages |",
        "",
        "## Per-Fixture Breakdown",
        "",
        "| Fixture | Base Prec | LSP Prec | Base Recall | LSP Recall | Unresolved Recall | LSP Edges | Base Wall (ms) | LSP Wall (ms) | Base RSS (MiB) | LSP RSS (MiB) | Ran / DNR |",
        "|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|",
    ]
    for f in summary["fixtures"]:
        b = f["baseline"]
        l = f["lsp"]
        d = f["delta"]
        lines.append(
            f"| `{f['fixture']}` | {_fmt_pct(b['precision'])} | {_fmt_pct(l['precision'])} "
            f"| {b['expected_found']}/{b['expected_total']} | {l['expected_found']}/{l['expected_total']} "
            f"| {d['newly_resolved_expected_count']}/{d['baseline_missed_expected']} "
            f"| {l['lsp_edges_added']} | {b['median_wall_ms']:.1f} | {l['median_wall_ms']:.1f} "
            f"| {b['median_rss_mb']:.1f} | {l['median_rss_mb']:.1f} "
            f"| {l['servers_ran']} / {l['did_not_run_total']} |"
        )
    fp_rows: list[tuple[str, str, dict]] = []
    for f in summary["fixtures"]:
        for arm in ("baseline", "lsp"):
            for detail in f[arm].get("false_positive_details") or []:
                fp_rows.append((f["fixture"], arm, detail))
    lines.append("")
    lines.append("## False-Positive Edge Diagnostics (HIGH Confidence)")
    lines.append("")
    if fp_rows:
        lines.append("| Fixture | Arm | Source | Target | Confidence | Resolution | Rule Kind | Row ID |")
        lines.append("|---|---|---|---|---:|---|---|---|")
        for fixture_name, arm, detail in fp_rows:
            row_id = detail.get("row_id") or "—"
            lines.append(
                f"| `{fixture_name}` | `{arm}` | `{detail['source']}` | `{detail['target']}` "
                f"| {detail['confidence']:.2f} | `{detail['resolution']}` | `{detail['rule_kind']}` | `{row_id}` |"
            )
    else:
        lines.append("No HIGH-confidence false-positive edges recorded.")
    lines.append("")
    return "\n".join(lines)


def main() -> int:
    repo_root = Path(__file__).resolve().parent.parent
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument(
        "--devmap",
        type=Path,
        default=repo_root / "rust" / "target" / "release" / "devmap",
    )
    parser.add_argument(
        "--accuracy-dir",
        type=Path,
        default=repo_root / "rust" / "testdata" / "accuracy",
    )
    parser.add_argument("--rounds", type=int, default=3)
    parser.add_argument("--lsp-timeout", type=int, default=45)
    parser.add_argument("--fixtures", type=str, default="")
    parser.add_argument(
        "--out",
        type=Path,
        default=repo_root / "benchmarks" / "results" / "lsp-accuracy",
    )
    args = parser.parse_args()

    devmap_bin = args.devmap.resolve()
    if not devmap_bin.is_file():
        raise SystemExit(f"devmap binary not found at {devmap_bin}")
    accuracy_dir = args.accuracy_dir.resolve()
    if not accuracy_dir.is_dir():
        raise SystemExit(f"accuracy dir not found at {accuracy_dir}")

    wanted = {f.strip() for f in args.fixtures.split(",") if f.strip()}
    fixture_dirs = sorted(
        p for p in accuracy_dir.iterdir() if p.is_dir() and (p / "edges.tsv").is_file()
    )
    if wanted:
        fixture_dirs = [p for p in fixture_dirs if p.name in wanted]
    if not fixture_dirs:
        raise SystemExit("no accuracy fixtures with edges.tsv found")

    results: list[dict] = []
    for fdir in fixture_dirs:
        sys.stderr.write(f"[lsp-bench] {fdir.name}...\n")
        results.append(benchmark_fixture(devmap_bin, fdir, args.rounds, args.lsp_timeout))

    summary = {
        "schema_version": 1,
        "git_head": git_head_sha(repo_root),
        "platform": f"{platform.system().lower()}/{platform.machine()}",
        "rounds": args.rounds,
        "lsp_timeout_s": args.lsp_timeout,
        "local_servers": detect_local_servers(),
        "aggregate": aggregate_results(results),
        "fixtures": results,
    }

    out_dir = args.out.resolve()
    out_dir.mkdir(parents=True, exist_ok=True)
    (out_dir / "summary.json").write_text(
        json.dumps(summary, indent=2, sort_keys=True) + "\n", encoding="utf-8"
    )
    (out_dir / "REPORT.md").write_text(
        render_markdown_report(summary), encoding="utf-8"
    )
    sys.stderr.write(f"[lsp-bench] wrote {out_dir / 'summary.json'} and {out_dir / 'REPORT.md'}\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
