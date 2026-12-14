#!/usr/bin/env python3
"""Compiler-verified 0.9-tier dead-symbol calibration harness.

Runs the real `devmap` binary on pinned Go, Rust, and TypeScript/TSX corpora
(or self-contained local smoke fixtures), extracts 0.9-tier dead-symbol
candidates, deletes each candidate definition in an isolated scratch checkout,
and compiles the repository with the real language compiler to measure true
deletion breakage rate.

Fails (exit code 1) if aggregate or per-corpus deletion breakage exceeds 5%.
"""

from __future__ import annotations

import argparse
import datetime as dt
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import Any, Dict, List, Optional, Tuple

from check_record_schema import REPO_ROOT, read_active_schema_versions

DEFAULT_CORPORA_PATH = Path(__file__).resolve().parent / "corpora.json"
DEFAULT_MAX_BREAKAGE_RATE = 0.05
CONFIDENT_TIER_MIN = 0.899


def resolve_devmap_binary(explicit: Optional[str] = None) -> Path:
    """Resolve the real devmap binary path."""
    candidates: List[Path] = []
    if explicit:
        candidates.append(Path(explicit))
    env_bin = os.environ.get("DEVMAP_BIN")
    if env_bin:
        candidates.append(Path(env_bin))
    suffix = ".exe" if os.name == "nt" else ""
    candidates.extend([
        REPO_ROOT / f"rust/target/release/devmap{suffix}",
        REPO_ROOT / f"rust/target/debug/devmap{suffix}",
    ])
    for cand in candidates:
        if cand.is_file():
            return cand.resolve()
    which = shutil.which("devmap")
    if which:
        return Path(which).resolve()
    raise FileNotFoundError(
        "Could not locate real `devmap` binary. Build it with "
        "`cargo build --locked -p devmap-cli --bin devmap` or pass --devmap-bin."
    )


def run_cmd(
    cmd: List[str],
    cwd: Path,
    timeout: int = 600,
    env: Optional[Dict[str, str]] = None,
) -> subprocess.CompletedProcess[str]:
    merged_env = os.environ.copy()
    if env:
        merged_env.update(env)
    return subprocess.run(
        cmd,
        cwd=str(cwd),
        capture_output=True,
        text=True,
        timeout=timeout,
        env=merged_env,
        check=False,
    )


def delete_symbol_declaration(file_path: Path, symbol_name: str, language: str) -> bool:
    """Remove the declaration of `symbol_name` from `file_path` in-place.

    Uses brace-depth tracking for Go/Rust/TS declarations so single-line and
    multi-line function/type/const declarations are cleanly excised.
    Returns True if a declaration was found and removed.
    """
    if not file_path.is_file():
        return False
    lines = file_path.read_text(encoding="utf-8", errors="replace").splitlines(keepends=True)
    escaped = re.escape(symbol_name)

    if language == "go":
        decl_re = re.compile(
            rf"^\s*(?:func\s+(?:\([^)]*\)\s*)?{escaped}\b|type\s+{escaped}\b|(?:var|const)\s+{escaped}\b)"
        )
    elif language == "rust":
        decl_re = re.compile(
            rf"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?(?:unsafe\s+)?(?:const\s+)?(?:fn|struct|enum|type|trait|static|const)\s+{escaped}\b"
        )
    else:  # typescript / tsx
        decl_re = re.compile(
            rf"^\s*(?:export\s+)?(?:async\s+)?(?:function|class|interface|type|const|let|var|enum)\s+{escaped}\b"
        )

    start_idx: Optional[int] = None
    for idx, line in enumerate(lines):
        if decl_re.search(line):
            start_idx = idx
            break
    if start_idx is None:
        return False

    # Walk forward balancing braces to find the end of the declaration.
    brace_depth = 0
    saw_open = False
    end_idx = start_idx
    for idx in range(start_idx, len(lines)):
        line = lines[idx]
        opens = line.count("{")
        closes = line.count("}")
        if opens > 0:
            saw_open = True
        brace_depth += opens - closes
        end_idx = idx
        if saw_open and brace_depth <= 0:
            break
        if not saw_open and (line.rstrip().endswith(";") or language == "go"):
            # Single-line type/const/var declaration without braces.
            if not line.rstrip().endswith("("):
                break

    new_lines = lines[:start_idx] + lines[end_idx + 1 :]
    file_path.write_text("".join(new_lines), encoding="utf-8")
    return True


def checkout_pinned_repo(corpus: Dict[str, Any], cache_dir: Path, work_dir: Path) -> Path:
    """Clone (or reuse cached mirror of) a pinned public repository at its commit."""
    name = corpus["name"]
    mirror = cache_dir / f"{name}.git"
    if not mirror.exists():
        mirror.parent.mkdir(parents=True, exist_ok=True)
        res = run_cmd(["git", "clone", "--bare", corpus["repo_url"], str(mirror)], cwd=cache_dir)
        if res.returncode != 0:
            raise RuntimeError(f"git clone {corpus['repo_url']} failed: {res.stderr.strip()}")
    else:
        run_cmd(["git", "--git-dir", str(mirror), "fetch", "--all", "--tags", "--quiet"], cwd=cache_dir)

    repo_dir = work_dir / name
    if repo_dir.exists():
        shutil.rmtree(repo_dir)
    res = run_cmd(["git", "clone", str(mirror), str(repo_dir)], cwd=work_dir)
    if res.returncode != 0:
        raise RuntimeError(f"local clone of {name} failed: {res.stderr.strip()}")

    target_ref = corpus.get("ref") or corpus["commit"]
    res = run_cmd(["git", "checkout", "--detach", target_ref], cwd=repo_dir)
    if res.returncode != 0:
        res = run_cmd(["git", "checkout", "--detach", corpus["commit"]], cwd=repo_dir)
        if res.returncode != 0:
            raise RuntimeError(f"git checkout {target_ref} in {name} failed: {res.stderr.strip()}")

    if corpus.get("setup_cmd"):
        setup = run_cmd(corpus["setup_cmd"], cwd=repo_dir)
        if setup.returncode != 0:
            raise RuntimeError(f"setup_cmd for {name} failed: {setup.stderr.strip()}")

    return repo_dir


def verify_corpus_deletion(
    devmap_bin: Path,
    repo_dir: Path,
    name: str,
    language: str,
    compile_cmd: List[str],
    test_compile_cmd: Optional[List[str]] = None,
    max_candidates: int = 50,
    confident_min: float = CONFIDENT_TIER_MIN,
) -> Dict[str, Any]:
    """Build DevMap index, query 0.9 dead symbols, delete each, and compile-check."""
    # Baseline compile check so broken checkouts never masquerade as deletion breakage.
    baseline = run_cmd(compile_cmd, cwd=repo_dir)
    if baseline.returncode != 0:
        raise RuntimeError(
            f"Baseline compile failed for {name} ({' '.join(compile_cmd)}):\n{baseline.stderr[-1000:]}"
        )

    with tempfile.TemporaryDirectory(prefix=f"devmap-cal-{name}-") as db_tmp:
        db_path = Path(db_tmp) / "devmap.sqlite"
        build_res = run_cmd(
            [str(devmap_bin), "--db", str(db_path), "--root", str(repo_dir), "--no-daemon", "build", "."],
            cwd=repo_dir,
        )
        if build_res.returncode != 0:
            raise RuntimeError(f"devmap build failed on {name}: {build_res.stderr}")

        dead_res = run_cmd(
            [
                str(devmap_bin),
                "--db",
                str(db_path),
                "--root",
                str(repo_dir),
                "--no-daemon",
                "--json",
                "dead",
                "--budget",
                "100000",
            ],
            cwd=repo_dir,
        )
        if dead_res.returncode != 0:
            raise RuntimeError(f"devmap dead failed on {name}: {dead_res.stderr}")

    payload = json.loads(dead_res.stdout)
    items = payload.get("items", [])
    confident = [
        it
        for it in items
        if float(it.get("confidence", 0.0)) >= confident_min and not it.get("is_exempt", False)
    ]

    tested = 0
    breakages = 0
    skipped_uneditable = 0
    trials: List[Dict[str, Any]] = []

    for item in confident[:max_candidates]:
        rel_path = item.get("file_path")
        sym_name = item.get("symbol_name")
        if not rel_path or not sym_name:
            continue
        target_file = repo_dir / rel_path
        removed = delete_symbol_declaration(target_file, sym_name, language)
        if not removed:
            skipped_uneditable += 1
            continue

        tested += 1
        comp = run_cmd(compile_cmd, cwd=repo_dir)
        broke = comp.returncode != 0
        if not broke and test_compile_cmd:
            tcomp = run_cmd(test_compile_cmd, cwd=repo_dir)
            broke = tcomp.returncode != 0

        if broke:
            breakages += 1
        trials.append({
            "symbol_hash": hashlib.sha256(f"{rel_path}::{sym_name}".encode()).hexdigest()[:12],
            "broke_compile": broke,
        })

        # Restore working tree cleanly before next candidate.
        run_cmd(["git", "checkout", "--", rel_path], cwd=repo_dir)

    breakage_rate = (breakages / tested) if tested > 0 else 0.0
    return {
        "name": name,
        "language": language,
        "confident_candidates": len(confident),
        "tested": tested,
        "skipped_uneditable": skipped_uneditable,
        "breakage_count": breakages,
        "breakage_rate": round(breakage_rate, 6),
        "trials": trials,
    }


def evaluate_calibration_report(
    corpus_results: List[Dict[str, Any]],
    store_schema: int,
    extraction_schema: str,
    max_breakage_rate: float = DEFAULT_MAX_BREAKAGE_RATE,
    devmap_version: str = "",
) -> Dict[str, Any]:
    """Aggregate per-corpus deletion results and apply the 5% falsification gate."""
    total_tested = sum(r["tested"] for r in corpus_results)
    total_breakages = sum(r["breakage_count"] for r in corpus_results)
    aggregate_rate = (total_breakages / total_tested) if total_tested > 0 else 0.0

    failures: List[str] = []
    if aggregate_rate > max_breakage_rate:
        failures.append(
            f"aggregate 0.9 deletion breakage {aggregate_rate:.2%} exceeds ceiling {max_breakage_rate:.2%}"
        )
    for r in corpus_results:
        if r["tested"] > 0 and r["breakage_rate"] > max_breakage_rate:
            failures.append(
                f"{r['name']} ({r['language']}): 0.9 deletion breakage {r['breakage_rate']:.2%} "
                f"exceeds ceiling {max_breakage_rate:.2%}"
            )

    return {
        "schema_version": 1,
        "generated_at": dt.datetime.now(dt.timezone.utc).isoformat(),
        "devmap_version": devmap_version,
        "store_schema_version": store_schema,
        "extraction_schema_version": extraction_schema,
        "thresholds": {
            "max_deletion_breakage_rate": max_breakage_rate,
        },
        "summary": {
            "corpora_count": len(corpus_results),
            "total_tested": total_tested,
            "total_breakages": total_breakages,
            "aggregate_breakage_rate": round(aggregate_rate, 6),
            "passed": len(failures) == 0,
            "failures": failures,
        },
        "corpora": corpus_results,
    }


def create_local_go_fixture(root: Path) -> Path:
    """Create a self-contained Go git repo with live + truly dead symbols."""
    repo = root / "local-go-fixture"
    repo.mkdir(parents=True, exist_ok=True)
    (repo / "go.mod").write_text("module example.com/calfixture\n\ngo 1.24\n", encoding="utf-8")
    (repo / "main.go").write_text(
        "package main\n\n"
        "func main() {\n"
        "\tliveHelper()\n"
        "}\n\n"
        "func liveHelper() {}\n\n"
        "func deadAlpha() int {\n"
        "\treturn 1\n"
        "}\n\n"
        "func deadBeta() int {\n"
        "\treturn 2\n"
        "}\n",
        encoding="utf-8",
    )
    run_cmd(["git", "init", "-q"], cwd=repo)
    run_cmd(["git", "config", "user.email", "ci@example.com"], cwd=repo)
    run_cmd(["git", "config", "user.name", "CI"], cwd=repo)
    run_cmd(["git", "add", "."], cwd=repo)
    run_cmd(["git", "commit", "-q", "-m", "fixture"], cwd=repo)
    return repo


def main(argv: Optional[List[str]] = None) -> int:
    parser = argparse.ArgumentParser(description="Compiler-verified dead-symbol calibration harness.")
    parser.add_argument("--corpora", type=Path, default=DEFAULT_CORPORA_PATH)
    parser.add_argument("--devmap-bin", type=str, default=None)
    parser.add_argument("--cache-dir", type=Path, default=Path(tempfile.gettempdir()) / "devmap-cal-cache")
    parser.add_argument("--output", type=Path, default=None, help="Write JSON calibration report to path")
    parser.add_argument("--local-fixtures", action="store_true", help="Run against local offline Go fixture")
    args = parser.parse_args(argv)

    devmap_bin = resolve_devmap_binary(args.devmap_bin)
    ver_res = run_cmd([str(devmap_bin), "--version"], cwd=REPO_ROOT)
    devmap_version = ver_res.stdout.strip()
    store_schema, extraction_schema = read_active_schema_versions(REPO_ROOT)

    results: List[Dict[str, Any]] = []
    max_breakage_rate = DEFAULT_MAX_BREAKAGE_RATE

    with tempfile.TemporaryDirectory(prefix="devmap-cal-work-") as work_tmp:
        work_dir = Path(work_tmp)
        if args.local_fixtures:
            go_repo = create_local_go_fixture(work_dir)
            results.append(
                verify_corpus_deletion(
                    devmap_bin=devmap_bin,
                    repo_dir=go_repo,
                    name="local-go-fixture",
                    language="go",
                    compile_cmd=["go", "build", "./..."],
                    test_compile_cmd=["go", "test", "-run=^$", "./..."],
                )
            )
        else:
            cfg = json.loads(args.corpora.read_text(encoding="utf-8"))
            max_breakage_rate = float(
                cfg.get("thresholds", {}).get("max_deletion_breakage_rate", DEFAULT_MAX_BREAKAGE_RATE)
            )
            for corpus in cfg["corpora"]:
                repo_dir = checkout_pinned_repo(corpus, args.cache_dir, work_dir)
                results.append(
                    verify_corpus_deletion(
                        devmap_bin=devmap_bin,
                        repo_dir=repo_dir,
                        name=corpus["name"],
                        language=corpus["language"],
                        compile_cmd=corpus["compile_cmd"],
                        test_compile_cmd=corpus.get("test_compile_cmd"),
                        max_candidates=int(corpus.get("max_candidates", 50)),
                    )
                )

    report = evaluate_calibration_report(
        corpus_results=results,
        store_schema=store_schema,
        extraction_schema=extraction_schema,
        max_breakage_rate=max_breakage_rate,
        devmap_version=devmap_version,
    )

    rendered = json.dumps(report, indent=2) + "\n"
    if args.output:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(rendered, encoding="utf-8")
    else:
        print(rendered)

    if not report["summary"]["passed"]:
        for failure in report["summary"]["failures"]:
            print(f"FAIL: {failure}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
