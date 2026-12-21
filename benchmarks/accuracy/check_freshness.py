#!/usr/bin/env python3
"""Offline CI freshness and completeness validator for committed accuracy runs.

Modeled on PR #889's 90-day competition freshness check (`check-parity-matrix.mjs`),
this script inspects the latest committed directory under `benchmarks/results/accuracy/`
completely offline (no network, no repo clones, no LSP servers) and verifies:
  1. Run date is within `max_age_days` (default 90) of `as_of_date` (UTC today).
  2. `provenance.repeats >= min_repeats` (default 3).
  3. Every repository in `benchmarks/accuracy/corpus.json` is present in provenance,
     `blast_radius.by_repo` (with cases > 0), and `regression_suspects.by_repo` (with cases > 0).
  4. Non-null `min`, `median`, `max`, and `p90` spread fields exist for:
     - `micro_precision`, `micro_recall`, `macro_precision`, `macro_recall` on
       `blast_radius.overall.devmap_impact.spread` and each repo's `devmap_impact.spread`.
     - `hit_at_5` on `regression_suspects.overall.devmap_suspects.spread` and each repo's
       `devmap_suspects.spread`.
"""
from __future__ import annotations

import argparse
from datetime import date, datetime, timezone
import json
from pathlib import Path
import re
import sys

DEFAULT_MAX_AGE_DAYS = 90
DEFAULT_MIN_REPEATS = 3
SPREAD_STAT_KEYS = ("min", "median", "max", "p90")
BLAST_SPREAD_METRICS = (
    "micro_precision",
    "micro_recall",
    "macro_precision",
    "macro_recall",
)
SUSPECTS_SPREAD_METRICS = ("hit_at_5",)
RUN_ID_DATE_RE = re.compile(r"^(\d{4})(\d{2})(\d{2})(?:T\d{6}Z)?-")


def _derive_run_date(run_id: str, summary: dict) -> date | None:
    run_date_str = summary.get("run_date")
    if isinstance(run_date_str, str):
        try:
            return date.fromisoformat(run_date_str[:10])
        except ValueError:
            pass
    ts = summary.get("provenance", {}).get("timestamp_utc")
    if isinstance(ts, str):
        try:
            return date.fromisoformat(ts[:10])
        except ValueError:
            pass
    m = RUN_ID_DATE_RE.match(run_id)
    if m:
        try:
            return date(int(m.group(1)), int(m.group(2)), int(m.group(3)))
        except ValueError:
            pass
    return None


def _has_non_null_spread(spread_obj: object, metric: str) -> bool:
    if not isinstance(spread_obj, dict):
        return False
    metric_spread = spread_obj.get(metric)
    if not isinstance(metric_spread, dict):
        return False
    return all(
        isinstance(metric_spread.get(stat), (int, float))
        and not isinstance(metric_spread.get(stat), bool)
        for stat in SPREAD_STAT_KEYS
    )


def discover_latest_accuracy_run(results_dir: Path) -> tuple[Path, dict, date | None] | None:
    if not results_dir.is_dir():
        return None
    candidates: list[tuple[str, str, Path, dict, date | None]] = []
    for entry in results_dir.iterdir():
        if not entry.is_dir():
            continue
        summary_path = entry / "summary.json"
        if not summary_path.is_file():
            continue
        try:
            summary = json.loads(summary_path.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError):
            continue
        if not isinstance(summary, dict):
            continue
        run_date = _derive_run_date(entry.name, summary)
        sort_date = run_date.isoformat() if run_date is not None else "0000-00-00"
        candidates.append((sort_date, entry.name, entry, summary, run_date))
    if not candidates:
        return None
    candidates.sort(key=lambda item: (item[0], item[1]), reverse=True)
    _, _, latest_dir, latest_summary, latest_date = candidates[0]
    return latest_dir, latest_summary, latest_date


def validate_accuracy_freshness(
    results_dir: Path,
    corpus_path: Path,
    *,
    max_age_days: int = DEFAULT_MAX_AGE_DAYS,
    min_repeats: int = DEFAULT_MIN_REPEATS,
    as_of_date: date | None = None,
) -> tuple[bool, list[str], dict]:
    today = as_of_date or datetime.now(timezone.utc).date()
    errors: list[str] = []

    if not corpus_path.is_file():
        return False, [f"corpus manifest not found: {corpus_path}"], {}
    corpus = json.loads(corpus_path.read_text(encoding="utf-8"))
    expected_repos = corpus.get("repositories", [])
    expected_names = [r["name"] for r in expected_repos if isinstance(r, dict) and "name" in r]
    if not expected_names:
        return False, [f"corpus manifest contains no repositories: {corpus_path}"], {}

    latest = discover_latest_accuracy_run(results_dir)
    if latest is None:
        return False, [f"no accuracy run directories with summary.json found under {results_dir}"], {}

    latest_dir, summary, run_date = latest
    run_id = summary.get("run_id") or latest_dir.name
    meta: dict = {
        "run_id": run_id,
        "run_dir": str(latest_dir),
        "run_date": run_date.isoformat() if run_date else None,
        "as_of_date": today.isoformat(),
    }

    # 1. Freshness check (<= max_age_days)
    if run_date is None:
        errors.append(f"{run_id}: unable to determine run date from summary.json or directory name")
    else:
        age_days = (today - run_date).days
        meta["age_days"] = age_days
        if age_days > max_age_days:
            errors.append(
                f"{run_id}: accuracy baseline is stale ({run_date.isoformat()}, {age_days} days old > "
                f"{max_age_days}-day limit as of {today.isoformat()})"
            )

    # 2. Repeats check (>= min_repeats)
    prov = summary.get("provenance", {})
    repeats = prov.get("repeats") if isinstance(prov, dict) else None
    meta["repeats"] = repeats
    if not isinstance(repeats, int) or isinstance(repeats, bool) or repeats < min_repeats:
        errors.append(
            f"{run_id}: provenance.repeats is {repeats!r}, required >= {min_repeats}"
        )

    # 3. Full corpus repository coverage
    prov_repos = prov.get("repositories", []) if isinstance(prov, dict) else []
    prov_names = {r.get("name") for r in prov_repos if isinstance(r, dict)}
    missing_prov = [name for name in expected_names if name not in prov_names]
    if missing_prov:
        errors.append(
            f"{run_id}: provenance.repositories omits corpus.json repositories: {', '.join(missing_prov)}"
        )

    blast = summary.get("blast_radius", {}) if isinstance(summary.get("blast_radius"), dict) else {}
    blast_overall = blast.get("overall", {}) if isinstance(blast.get("overall"), dict) else {}
    blast_by_repo = blast.get("by_repo", {}) if isinstance(blast.get("by_repo"), dict) else {}

    susp = summary.get("regression_suspects", {}) if isinstance(summary.get("regression_suspects"), dict) else {}
    susp_overall = susp.get("overall", {}) if isinstance(susp.get("overall"), dict) else {}
    susp_by_repo = susp.get("by_repo", {}) if isinstance(susp.get("by_repo"), dict) else {}

    for name in expected_names:
        repo_blast = blast_by_repo.get(name)
        if not isinstance(repo_blast, dict) or repo_blast.get("devmap_impact", {}).get("cases", 0) <= 0:
            errors.append(f"{run_id}: blast_radius.by_repo omits or has 0 cases for '{name}'")
        repo_susp = susp_by_repo.get(name)
        if not isinstance(repo_susp, dict) or repo_susp.get("devmap_suspects", {}).get("cases", 0) <= 0:
            errors.append(f"{run_id}: regression_suspects.by_repo omits or has 0 cases for '{name}'")

    # 4. Non-null precision, recall, and Hit@5 spread fields
    overall_impact_spread = blast_overall.get("devmap_impact", {}).get("spread")
    for metric in BLAST_SPREAD_METRICS:
        if not _has_non_null_spread(overall_impact_spread, metric):
            errors.append(
                f"{run_id}: blast_radius.overall.devmap_impact.spread.{metric} is missing or contains null stats"
            )

    overall_susp_spread = susp_overall.get("devmap_suspects", {}).get("spread")
    for metric in SUSPECTS_SPREAD_METRICS:
        if not _has_non_null_spread(overall_susp_spread, metric):
            errors.append(
                f"{run_id}: regression_suspects.overall.devmap_suspects.spread.{metric} is missing or contains null stats"
            )

    for name in expected_names:
        repo_impact_spread = blast_by_repo.get(name, {}).get("devmap_impact", {}).get("spread")
        for metric in BLAST_SPREAD_METRICS:
            if not _has_non_null_spread(repo_impact_spread, metric):
                errors.append(
                    f"{run_id}: blast_radius.by_repo.{name}.devmap_impact.spread.{metric} is missing or contains null stats"
                )
        repo_susp_spread = susp_by_repo.get(name, {}).get("devmap_suspects", {}).get("spread")
        for metric in SUSPECTS_SPREAD_METRICS:
            if not _has_non_null_spread(repo_susp_spread, metric):
                errors.append(
                    f"{run_id}: regression_suspects.by_repo.{name}.devmap_suspects.spread.{metric} is missing or contains null stats"
                )

    return len(errors) == 0, errors, meta


def main(argv: list[str] | None = None) -> int:
    repo_root = Path(__file__).resolve().parent.parent.parent
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument(
        "--results-dir",
        type=Path,
        default=repo_root / "benchmarks" / "results" / "accuracy",
        help="Directory containing committed accuracy run folders",
    )
    parser.add_argument(
        "--corpus",
        type=Path,
        default=repo_root / "benchmarks" / "accuracy" / "corpus.json",
        help="Path to corpus.json listing required repositories",
    )
    parser.add_argument(
        "--max-age-days",
        type=int,
        default=DEFAULT_MAX_AGE_DAYS,
        help=f"Maximum allowed age in days for latest accuracy run (default: {DEFAULT_MAX_AGE_DAYS})",
    )
    parser.add_argument(
        "--min-repeats",
        type=int,
        default=DEFAULT_MIN_REPEATS,
        help=f"Minimum required repeats in provenance.repeats (default: {DEFAULT_MIN_REPEATS})",
    )
    parser.add_argument(
        "--as-of",
        default=None,
        help="Override UTC reference date (YYYY-MM-DD) for deterministic testing",
    )
    parser.add_argument(
        "--fail-on-stale",
        action="store_true",
        default=False,
        help="Exit non-zero if any freshness, repeats, coverage, or spread check fails",
    )
    args = parser.parse_args(argv)

    as_of: date | None = None
    if args.as_of:
        try:
            as_of = date.fromisoformat(args.as_of)
        except ValueError as exc:
            print(f"invalid --as-of date {args.as_of!r}: {exc}", file=sys.stderr)
            return 2

    ok, errors, meta = validate_accuracy_freshness(
        args.results_dir,
        args.corpus,
        max_age_days=args.max_age_days,
        min_repeats=args.min_repeats,
        as_of_date=as_of,
    )
    if ok:
        print(
            f"OK: accuracy baseline {meta.get('run_id')} ({meta.get('run_date')}, "
            f"{meta.get('age_days')}d old, repeats={meta.get('repeats')}) passed all freshness, "
            f"coverage, and spread checks."
        )
        return 0

    for err in errors:
        print(f"ERROR: {err}", file=sys.stderr)
    return 1 if args.fail_on_stale else 0


if __name__ == "__main__":
    raise SystemExit(main())
