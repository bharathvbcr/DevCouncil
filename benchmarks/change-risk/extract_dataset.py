#!/usr/bin/env python3
"""Offline dataset extraction for per-repo change-risk benchmarking.

Reuses the bounded git history (`COMMIT_CAP = 2_000`), bounded `git blame`
(`BLAME_DEADLINE = 20s`, `BLAME_OUTPUT_CAP = 32 MiB`), and single-parent hunk
attribution rules from `rust/dc-regress/src/{history.rs,blame.rs,change.rs}`.

Enforces:
- Owner repository exclusions (`GitPulse`, `DevCouncil`, `Manvi`, `Portfolio-VBCR`)
- Offline, clean-worktree execution (`GIT_TERMINAL_PROMPT=0`, `CARGO_NET_OFFLINE=true`,
  `GOPROXY=off`, `NO_PROXY=*`)
- Strict causal feature computation and `first_fix_timestamp` tracking to prevent
  future label leakage across temporal splits.
"""
from __future__ import annotations

from collections import Counter, defaultdict
import math
import os
from pathlib import Path
import re
import sqlite3
import subprocess
import tempfile
from typing import Any

# Mirrors `benchmarks/accuracy/corpus.json`
EXCLUDED_OWNER_REPOS = frozenset({"gitpulse", "devcouncil", "manvi", "portfolio-vbcr"})

# Mirrors `rust/dc-regress/src/history.rs:L24-L41`
HISTORY_DEADLINE_S = 15.0
COMMIT_CAP = 2_000
LOG_OUTPUT_CAP = 4 * 1024 * 1024

# Mirrors `rust/dc-regress/src/blame.rs:L21-L32`
BLAME_DEADLINE_S = 20.0
BLAME_OUTPUT_CAP = 32 * 1024 * 1024

# Mirrors `rust/dc-regress/src/change.rs:L53-L60`
MAX_CHANGED_FILES = 1_000

# Bounds per fix commit so megadiff refactors never stall blame attribution.
MAX_BLAME_HUNKS_PER_FIX = 16
MAX_BLAME_FILES_PER_FIX = 8
CHURN_WINDOW_SECONDS = 90 * 24 * 3600

FIX_SUBJECT_RE = re.compile(
    r"\b(fix(?:es|ed|ing)?|bug(?:fix)?|regress(?:ion)?|crash(?:es)?|panic|race|deadlock|leak|overflow|underflow|broken|incorrect|wrong)\b",
    re.IGNORECASE,
)
REVERT_SUBJECT_RE = re.compile(r"^Revert\s+\"", re.IGNORECASE)
REVERT_BODY_SHA_RE = re.compile(r"This reverts commit\s+([0-9a-f]{7,40})", re.IGNORECASE)
HUNK_HEADER_RE = re.compile(r"^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@")

# Lightweight symbol/import patterns for static graph approximation across Rust, Go, TS.
SYMBOL_DEF_RE = re.compile(
    r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?(?:fn|struct|enum|trait|impl|type|func|export\s+(?:default\s+)?(?:async\s+)?(?:function|class|interface|type|const))\s+([A-Za-z_][A-Za-z0-9_]*)",
)
IDENT_RE = re.compile(r"\b([A-Za-z_][A-Za-z0-9_]{2,})\b")

CANONICAL_FEATURES = (
    "blast_radius",
    "call_fan_in",
    "touched_symbols",
    "hot_file_overlap",
    "total_body_nodes",
    "file_churn",
    "prior_fix_density",
    "prior_revert_density",
    "diff_dispersion",
    "diff_loc",
)


def offline_env() -> dict[str, str]:
    """Return offline environment variables matching `benchmarks/accuracy/README.md`."""
    return {
        **os.environ,
        "GIT_TERMINAL_PROMPT": "0",
        "GIT_CONFIG_GLOBAL": "/dev/null",
        "GOPROXY": "off",
        "CARGO_NET_OFFLINE": "true",
        "NO_PROXY": "*",
    }


def validate_non_owner_repo(repo_name: str, repo_slug: str = "") -> None:
    """Reject owner repositories per `benchmarks/accuracy/corpus.json`."""
    candidates = {
        repo_name.strip().lower(),
        repo_slug.strip().lower(),
        repo_slug.strip().lower().split("/")[-1] if repo_slug else "",
    }
    for cand in candidates:
        if cand in EXCLUDED_OWNER_REPOS:
            raise ValueError(
                f"excluded owner repository {cand!r} is forbidden in external change-risk benchmarks"
            )


def run_git_bounded(
    repo: Path,
    args: list[str],
    timeout: float = HISTORY_DEADLINE_S,
    output_cap: int = LOG_OUTPUT_CAP,
) -> str:
    proc = subprocess.run(
        ["git", "-c", "core.quotePath=false", "-C", str(repo), *args],
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        env=offline_env(),
        timeout=timeout,
    )
    if proc.returncode != 0:
        raise RuntimeError(f"git {' '.join(args)} failed ({proc.returncode}): {proc.stderr.strip()[:300]}")
    if len(proc.stdout.encode("utf-8", errors="replace")) > output_cap:
        raise RuntimeError(f"git {' '.join(args)} exceeded output cap of {output_cap} bytes")
    return proc.stdout


def ensure_clean_pinned_checkout(repo: Path, pinned_commit: str) -> None:
    run_git_bounded(repo, ["checkout", "--detach", "--force", pinned_commit], timeout=30.0)
    run_git_bounded(repo, ["clean", "-fdx"], timeout=30.0)
    status = run_git_bounded(repo, ["status", "--porcelain"], timeout=15.0).strip()
    if status:
        raise RuntimeError(f"worktree {repo} not clean after checkout {pinned_commit}: {status[:200]}")


def is_fix_commit(subject: str, body: str = "") -> bool:
    if is_revert_commit(subject, body):
        return True
    return bool(FIX_SUBJECT_RE.search(subject))


def is_revert_commit(subject: str, body: str = "") -> bool:
    return bool(REVERT_SUBJECT_RE.search(subject) or REVERT_BODY_SHA_RE.search(body))


def extract_reverted_shas(body: str) -> list[str]:
    return [m.group(1) for m in REVERT_BODY_SHA_RE.finditer(body)]


def is_source_file(path: str, extensions: tuple[str, ...]) -> bool:
    if not extensions:
        return True
    return any(path.endswith(ext) for ext in extensions)


def build_static_graph_metrics(repo: Path, extensions: tuple[str, ...]) -> dict[str, dict[str, float]]:
    """Compute per-file structural graph metrics at the pinned snapshot.

    Produces `symbol_count`, `total_body_nodes`, `call_fan_in`, and 2-hop
    `blast_radius` for every indexed source file using pure Python so the
    benchmark stays 100% offline and dependency-free.
    """
    file_defs: dict[str, set[str]] = {}
    file_tokens: dict[str, set[str]] = {}
    file_lines: dict[str, int] = {}
    symbol_to_files: dict[str, set[str]] = defaultdict(set)

    tracked_out = run_git_bounded(repo, ["ls-files"], timeout=15.0)
    source_files = [
        p.strip()
        for p in tracked_out.splitlines()
        if p.strip() and is_source_file(p.strip(), extensions)
    ]

    for rel in source_files:
        full = repo / rel
        if not full.is_file():
            continue
        try:
            text = full.read_text(encoding="utf-8", errors="replace")
        except OSError:
            continue
        lines = text.splitlines()
        file_lines[rel] = len(lines)
        defs: set[str] = set()
        for line in lines:
            m = SYMBOL_DEF_RE.match(line)
            if m:
                sym = m.group(1)
                if len(sym) >= 3:
                    defs.add(sym)
                    symbol_to_files[sym].add(rel)
        file_defs[rel] = defs
        file_tokens[rel] = set(IDENT_RE.findall(text))

    # Keep only reasonably specific symbols (defined in <= 5 files) to avoid noise.
    specific_symbols = {sym: owners for sym, owners in symbol_to_files.items() if len(owners) <= 5}

    # Build directed file-level reference graph: caller -> callee.
    inbound: dict[str, set[str]] = defaultdict(set)
    for caller, tokens in file_tokens.items():
        for tok in tokens:
            owners = specific_symbols.get(tok)
            if not owners:
                continue
            for callee in owners:
                if callee != caller:
                    inbound[callee].add(caller)

    metrics: dict[str, dict[str, float]] = {}
    for rel in source_files:
        callers_1hop = inbound.get(rel, set())
        blast = set(callers_1hop)
        for c1 in callers_1hop:
            blast.update(inbound.get(c1, set()))
        blast.discard(rel)
        # Approximate body AST node count (~4 AST nodes per non-empty line).
        body_nodes = float(file_lines.get(rel, 0) * 4)
        metrics[rel] = {
            "symbol_count": float(max(1, len(file_defs.get(rel, set())))),
            "total_body_nodes": body_nodes,
            "call_fan_in": float(len(callers_1hop)),
            "blast_radius": float(len(blast)),
        }
    return metrics


def resolve_devmap_binary(devmap_bin: Path | str | None = None) -> Path | None:
    """Locate a compiled `devmap` binary for offline fold-aligned CSR snapshots."""
    if devmap_bin is not None:
        cand = Path(devmap_bin)
        return cand if cand.is_file() else None
    repo_root = Path(__file__).resolve().parents[2]
    for rel in (
        "rust/target/release/devmap",
        "rust/target/debug/devmap",
    ):
        cand = repo_root / rel
        if cand.is_file():
            return cand
    return None


def extract_graph_metrics_from_devmap_db(
    db_path: Path,
    extensions: tuple[str, ...],
) -> dict[str, dict[str, float]]:
    """Read per-file structural graph metrics from a DevMap SQLite/CSR snapshot.

    Uses the latest generation's `paths`, `generation_nodes`, and `edge_rows`
    (cross-file non-`Contains` resolved edges) to compute `symbol_count`,
    `total_body_nodes`, `call_fan_in`, and 2-hop `blast_radius`.
    """
    con = sqlite3.connect(str(db_path))
    try:
        cur = con.cursor()
        gen_row = cur.execute("SELECT MAX(id) FROM generations").fetchone()
        if not gen_row or gen_row[0] is None:
            return {}
        gen_id = int(gen_row[0])

        id_to_path: dict[int, str] = {}
        for fid, fpath in cur.execute("SELECT id, path FROM paths").fetchall():
            norm = str(fpath).lstrip("./")
            if is_source_file(norm, extensions):
                id_to_path[int(fid)] = norm

        symbol_counts: Counter[str] = Counter()
        body_nodes_by_file: Counter[str] = Counter()
        for fid, kind, bnodes in cur.execute(
            "SELECT file_id, kind, COALESCE(body_nodes, 0) FROM generation_nodes WHERE generation_id = ?",
            (gen_id,),
        ).fetchall():
            rel = id_to_path.get(int(fid))
            if rel is None:
                continue
            if kind != "File":
                symbol_counts[rel] += 1
            body_nodes_by_file[rel] += int(bnodes or 0)

        inbound: dict[str, set[str]] = defaultdict(set)
        for src_id, dst_id, edge_kind in cur.execute(
            """
            SELECT source_file_id, target_file_id, edge_kind
            FROM edge_rows
            WHERE valid_from <= ? AND (valid_to IS NULL OR valid_to > ?)
              AND source_file_id != target_file_id
              AND edge_kind != 'Contains'
            """,
            (gen_id, gen_id),
        ).fetchall():
            src = id_to_path.get(int(src_id))
            dst = id_to_path.get(int(dst_id))
            if src is not None and dst is not None and src != dst:
                inbound[dst].add(src)
    finally:
        con.close()

    metrics: dict[str, dict[str, float]] = {}
    for rel in id_to_path.values():
        callers_1hop = inbound.get(rel, set())
        blast = set(callers_1hop)
        for c1 in callers_1hop:
            blast.update(inbound.get(c1, set()))
        blast.discard(rel)
        metrics[rel] = {
            "symbol_count": float(max(1, symbol_counts.get(rel, 0))),
            "total_body_nodes": float(body_nodes_by_file.get(rel, 0)),
            "call_fan_in": float(len(callers_1hop)),
            "blast_radius": float(len(blast)),
        }
    return metrics


def build_devmap_csr_snapshot_metrics(
    repo_path: Path,
    snapshot_sha: str,
    extensions: tuple[str, ...],
    devmap_bin: Path | str | None = None,
    build_timeout_s: float = 120.0,
) -> tuple[dict[str, dict[str, float]], str]:
    """Build a fold-aligned DevMap CSR graph snapshot at `snapshot_sha`.

    Creates a clean detached git worktree at `snapshot_sha` (offline) so no
    future commits after the temporal split boundary can leak into graph
    features. Runs `devmap build --no-daemon --progress never` when a compiled
    `devmap` binary is available, falling back to snapshot-aligned static graph
    extraction otherwise.
    """
    resolved_bin = resolve_devmap_binary(devmap_bin)
    with tempfile.TemporaryDirectory(prefix="devmap-fold-snap-") as tmp_str:
        tmp_dir = Path(tmp_str)
        wt_dir = tmp_dir / "wt"
        db_path = tmp_dir / "devmap.sqlite"
        run_git_bounded(
            repo_path,
            ["worktree", "add", "--detach", "--force", str(wt_dir), snapshot_sha],
            timeout=30.0,
        )
        try:
            if resolved_bin is not None:
                proc = subprocess.run(
                    [
                        str(resolved_bin),
                        "build",
                        "--no-daemon",
                        "--progress",
                        "never",
                        "--db",
                        str(db_path),
                        str(wt_dir),
                    ],
                    capture_output=True,
                    text=True,
                    encoding="utf-8",
                    errors="replace",
                    env=offline_env(),
                    timeout=build_timeout_s,
                )
                if proc.returncode != 0:
                    raise RuntimeError(
                        f"devmap build failed at {snapshot_sha} ({proc.returncode}): {proc.stderr.strip()[:300]}"
                    )
                metrics = extract_graph_metrics_from_devmap_db(db_path, extensions)
                return metrics, "devmap_csr_snapshot"
            metrics = build_static_graph_metrics(wt_dir, extensions)
            return metrics, "static_snapshot_fallback"
        finally:
            try:
                run_git_bounded(repo_path, ["worktree", "remove", "--force", str(wt_dir)], timeout=30.0)
            except (RuntimeError, subprocess.TimeoutExpired):
                pass
            try:
                run_git_bounded(repo_path, ["worktree", "prune"], timeout=15.0)
            except (RuntimeError, subprocess.TimeoutExpired):
                pass


def apply_graph_snapshot_to_rows(
    rows: list[dict[str, Any]],
    graph_metrics: dict[str, dict[str, float]],
) -> list[dict[str, Any]]:
    """Return shallow-copied commit rows with graph features recomputed from `graph_metrics`."""
    updated: list[dict[str, Any]] = []
    for row in rows:
        files = row.get("files") or []
        feats = dict(row["features"])
        if files:
            feats["blast_radius"] = round(
                sum(graph_metrics.get(f, {}).get("blast_radius", 0.0) for f in files), 4
            )
            feats["call_fan_in"] = round(
                sum(graph_metrics.get(f, {}).get("call_fan_in", 0.0) for f in files), 4
            )
            feats["touched_symbols"] = round(
                sum(graph_metrics.get(f, {}).get("symbol_count", 1.0) for f in files), 4
            )
            feats["total_body_nodes"] = round(
                sum(graph_metrics.get(f, {}).get("total_body_nodes", 0.0) for f in files), 4
            )
        copied = dict(row)
        copied["features"] = feats
        updated.append(copied)
    return updated


def parse_deleted_preimage_hunks(diff_text: str, extensions: tuple[str, ...]) -> list[tuple[str, int, int]]:
    """Parse pre-image modified/deleted line ranges from `git diff --unified=0`."""
    hunks: list[tuple[str, int, int]] = []
    current_file: str | None = None
    seen_files: set[str] = set()

    for line in diff_text.splitlines():
        if line.startswith("diff --git "):
            current_file = None
        elif line.startswith("--- a/"):
            candidate = line[6:].strip()
            if is_source_file(candidate, extensions):
                current_file = candidate
        elif line.startswith("@@@ "):
            # Combined diff (merge): refuse per `rust/dc-regress/src/change.rs:L28-L32`.
            return []
        elif line.startswith("@@ ") and current_file:
            m = HUNK_HEADER_RE.match(line)
            if not m:
                continue
            old_start = int(m.group(1))
            old_count = int(m.group(2)) if m.group(2) is not None else 1
            if old_count <= 0 or old_start <= 0:
                continue
            if current_file not in seen_files:
                if len(seen_files) >= MAX_BLAME_FILES_PER_FIX:
                    continue
                seen_files.add(current_file)
            old_end = old_start + min(old_count, 50) - 1
            hunks.append((current_file, old_start, old_end))
            if len(hunks) >= MAX_BLAME_HUNKS_PER_FIX:
                break
    return hunks


def blame_preimage_hunks(
    repo: Path,
    parent_sha: str,
    hunks: list[tuple[str, int, int]],
) -> set[str]:
    """Run bounded `git blame --line-porcelain` on pre-image hunks of a fix commit."""
    blamed: set[str] = set()
    for path, start, end in hunks:
        try:
            out = run_git_bounded(
                repo,
                ["blame", "--line-porcelain", "-L", f"{start},{end}", parent_sha, "--", path],
                timeout=BLAME_DEADLINE_S,
                output_cap=BLAME_OUTPUT_CAP,
            )
        except (RuntimeError, subprocess.TimeoutExpired):
            continue
        for line in out.splitlines():
            parts = line.split()
            if len(parts) >= 3 and len(parts[0]) == 40 and all(c in "0123456789abcdef" for c in parts[0]):
                if not all(c == "0" for c in parts[0]):
                    blamed.add(parts[0])
    return blamed


def shannon_dispersion(file_locs: dict[str, int]) -> float:
    """Compute diff dispersion: file count + Shannon entropy of LOC across files + distinct dirs."""
    n_files = len(file_locs)
    if n_files == 0:
        return 0.0
    total = sum(max(1, v) for v in file_locs.values())
    entropy = 0.0
    for v in file_locs.values():
        p = max(1, v) / total
        if p > 0.0:
            entropy -= p * math.log2(p)
    dirs = {str(Path(p).parent) for p in file_locs}
    return round(float(n_files) + entropy + 0.5 * float(len(dirs)), 4)


def label_for_split(commit_row: dict[str, Any], split_timestamp: int, is_train: bool) -> int:
    """Return binary defect label for a commit with strict temporal leakage prevention.

    For training commits (`is_train=True`), a commit is labeled defective (`1`) ONLY
    if its fixing or reverting commit occurred strictly before `split_timestamp`.
    For held-out test commits (`is_train=False`), returns the full observed label.
    """
    first_fix_ts = commit_row.get("first_fix_timestamp")
    if first_fix_ts is None:
        return 0
    if is_train:
        return 1 if int(first_fix_ts) < int(split_timestamp) else 0
    return 1


def extract_repo_dataset(
    repo_path: Path,
    repo_name: str,
    repo_slug: str,
    pinned_commit: str,
    extensions: tuple[str, ...],
    commit_cap: int = COMMIT_CAP,
    checkout_pinned: bool = True,
) -> dict[str, Any]:
    """Extract chronological commit features and defect labels for one repository."""
    validate_non_owner_repo(repo_name, repo_slug)
    if checkout_pinned:
        ensure_clean_pinned_checkout(repo_path, pinned_commit)

    # 1. Static file-level graph metrics at pinned snapshot.
    graph_metrics = build_static_graph_metrics(repo_path, extensions)

    # 2. Bounded commit log (`COMMIT_CAP = 2_000`), oldest first.
    fmt = "%x1e%H%x1f%P%x1f%ct%x1f%s%x1f%b%x1f"
    log_raw = run_git_bounded(
        repo_path,
        [
            "log",
            "--first-parent",
            f"-n{min(commit_cap, COMMIT_CAP)}",
            f"--format={fmt}",
            "--numstat",
            pinned_commit,
        ],
        timeout=30.0,
        output_cap=LOG_OUTPUT_CAP * 4,
    )

    parsed_commits: list[dict[str, Any]] = []
    sha_to_index: dict[str, int] = {}
    short_to_full: dict[str, str] = {}

    chunks = log_raw.split("\x1e")
    raw_entries: list[dict[str, Any]] = []
    for chunk in chunks:
        chunk = chunk.strip()
        if not chunk:
            continue
        fields = chunk.split("\x1f")
        if len(fields) < 6:
            continue
        sha = fields[0].strip()
        parents = [p for p in fields[1].strip().split() if p]
        try:
            timestamp = int(fields[2].strip())
        except ValueError:
            continue
        subject = fields[3].strip()
        body = fields[4].strip()
        numstat_block = fields[5]

        file_locs: dict[str, int] = {}
        for line in numstat_block.splitlines():
            parts = line.split("\t")
            if len(parts) == 3 and (parts[0].isdigit() or parts[0] == "-") and (parts[1].isdigit() or parts[1] == "-"):
                added = int(parts[0]) if parts[0].isdigit() else 0
                deleted = int(parts[1]) if parts[1].isdigit() else 0
                fpath = parts[2].strip()
                if is_source_file(fpath, extensions):
                    file_locs[fpath] = file_locs.get(fpath, 0) + added + deleted

        # Refuse merge commits (`parents > 1`) per `rust/dc-regress/src/change.rs:L28-L32`.
        if len(parents) > 1:
            continue
        if len(file_locs) == 0 or len(file_locs) > MAX_CHANGED_FILES:
            continue

        raw_entries.append(
            {
                "sha": sha,
                "parent": parents[0] if parents else None,
                "timestamp": timestamp,
                "subject": subject,
                "body": body,
                "file_locs": file_locs,
                "is_fix": is_fix_commit(subject, body),
                "is_revert": is_revert_commit(subject, body),
            }
        )

    # Reverse to chronological order (oldest -> newest).
    raw_entries.reverse()
    for idx, entry in enumerate(raw_entries):
        sha_to_index[entry["sha"]] = idx
        short_to_full[entry["sha"][:7]] = entry["sha"]
        short_to_full[entry["sha"][:10]] = entry["sha"]
        short_to_full[entry["sha"]] = entry["sha"]

    # 3. Attribute bug-introducing commits via revert SHAs and bounded `git blame`.
    first_fix_ts_by_sha: dict[str, int] = {}
    fix_commit_count = 0
    revert_commit_count = 0

    for entry in raw_entries:
        if entry["is_revert"]:
            revert_commit_count += 1
            for rev_sha in extract_reverted_shas(entry["body"]):
                full_sha = short_to_full.get(rev_sha) or short_to_full.get(rev_sha[:10]) or short_to_full.get(rev_sha[:7])
                if full_sha and full_sha != entry["sha"] and full_sha in sha_to_index:
                    if sha_to_index[full_sha] < sha_to_index[entry["sha"]]:
                        prev = first_fix_ts_by_sha.get(full_sha)
                        if prev is None or entry["timestamp"] < prev:
                            first_fix_ts_by_sha[full_sha] = entry["timestamp"]

        if entry["is_fix"] and entry["parent"]:
            fix_commit_count += 1
            try:
                diff_text = run_git_bounded(
                    repo_path,
                    ["diff", "--unified=0", "--no-renames", entry["parent"], entry["sha"]],
                    timeout=HISTORY_DEADLINE_S,
                    output_cap=LOG_OUTPUT_CAP,
                )
            except (RuntimeError, subprocess.TimeoutExpired):
                continue
            hunks = parse_deleted_preimage_hunks(diff_text, extensions)
            if not hunks:
                continue
            blamed_shas = blame_preimage_hunks(repo_path, entry["parent"], hunks)
            for bsha in blamed_shas:
                if bsha != entry["sha"] and bsha in sha_to_index:
                    if sha_to_index[bsha] < sha_to_index[entry["sha"]]:
                        prev = first_fix_ts_by_sha.get(bsha)
                        if prev is None or entry["timestamp"] < prev:
                            first_fix_ts_by_sha[bsha] = entry["timestamp"]

    # 4. Compute strictly causal features in chronological order.
    file_history_ts: dict[str, list[int]] = defaultdict(list)
    file_prior_commits: Counter[str] = Counter()
    file_prior_fixes: Counter[str] = Counter()
    file_prior_reverts: Counter[str] = Counter()

    for entry in raw_entries:
        ts = entry["timestamp"]
        window_start = ts - CHURN_WINDOW_SECONDS
        file_locs: dict[str, int] = entry["file_locs"]
        files = list(file_locs.keys())

        # Determine causal top-10% hot files as of timestamp `ts`.
        recent_counts: dict[str, int] = {}
        for f, timestamps in file_history_ts.items():
            # timestamps is sorted ascending; count entries >= window_start
            cnt = 0
            for prev_ts in reversed(timestamps):
                if prev_ts >= window_start:
                    cnt += 1
                else:
                    break
            if cnt > 0:
                recent_counts[f] = cnt

        hot_files: set[str] = set()
        if recent_counts:
            top_k = max(1, int(math.ceil(0.10 * len(recent_counts))))
            ranked = sorted(recent_counts.items(), key=lambda kv: (-kv[1], kv[0]))
            hot_files = {f for f, _ in ranked[:top_k]}

        file_churn = sum(recent_counts.get(f, 0) for f in files)
        prior_total = sum(file_prior_commits.get(f, 0) for f in files)
        prior_fixes = sum(file_prior_fixes.get(f, 0) for f in files)
        prior_reverts = sum(file_prior_reverts.get(f, 0) for f in files)
        prior_fix_density = (prior_fixes / prior_total) if prior_total > 0 else 0.0
        prior_revert_density = (prior_reverts / prior_total) if prior_total > 0 else 0.0
        hot_file_overlap = sum(1 for f in files if f in hot_files)

        blast_radius = sum(graph_metrics.get(f, {}).get("blast_radius", 0.0) for f in files)
        call_fan_in = sum(graph_metrics.get(f, {}).get("call_fan_in", 0.0) for f in files)
        touched_symbols = sum(graph_metrics.get(f, {}).get("symbol_count", 1.0) for f in files)
        total_body_nodes = sum(graph_metrics.get(f, {}).get("total_body_nodes", 0.0) for f in files)
        diff_loc = float(sum(file_locs.values()))
        diff_dispersion = shannon_dispersion(file_locs)

        parsed_commits.append(
            {
                "sha": entry["sha"],
                "timestamp": ts,
                "files": files,
                "is_fix_commit": entry["is_fix"],
                "is_revert_commit": entry["is_revert"],
                "first_fix_timestamp": first_fix_ts_by_sha.get(entry["sha"]),
                "features": {
                    "blast_radius": round(blast_radius, 4),
                    "call_fan_in": round(call_fan_in, 4),
                    "touched_symbols": round(touched_symbols, 4),
                    "hot_file_overlap": float(hot_file_overlap),
                    "total_body_nodes": round(total_body_nodes, 4),
                    "file_churn": float(file_churn),
                    "prior_fix_density": round(prior_fix_density, 6),
                    "prior_revert_density": round(prior_revert_density, 6),
                    "diff_dispersion": diff_dispersion,
                    "diff_loc": diff_loc,
                },
            }
        )

        # Update causal state AFTER recording features for this commit.
        for f in files:
            file_history_ts[f].append(ts)
            file_prior_commits[f] += 1
            if entry["is_fix"]:
                file_prior_fixes[f] += 1
            if entry["is_revert"]:
                file_prior_reverts[f] += 1

    return {
        "repo_name": repo_name,
        "repo_slug": repo_slug,
        "pinned_commit": pinned_commit,
        "commit_cap": min(commit_cap, COMMIT_CAP),
        "total_commits": len(parsed_commits),
        "fix_commits_scanned": fix_commit_count,
        "revert_commits_scanned": revert_commit_count,
        "labeled_defective_commits": sum(1 for c in parsed_commits if c["first_fix_timestamp"] is not None),
        "commits": parsed_commits,
    }
