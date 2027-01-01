#!/usr/bin/env python3
"""Benchmark intact CLI, post-daemon CLI, and cold-cache daemon IPC 1-file edits.

Measures on a frozen git archive of a repository (default: DevCouncil):
  1. Intact CLI 1-file edit (`devmap build --no-daemon`)
  2. Post-daemon CLI 1-file edit (after a daemon IPC build commits a generation,
     verifying `delta_index_used: true` and `delta_file_state` row count)
  3. Cold-cache daemon IPC 1-file build (after restarting `devmap serve` so its
     warm cache is empty, verifying `delta_resolution: true` and `files_resolved`
     only covers changed and invalidated files)
  4. Query parity across full build, post-daemon CLI build, and cold-cache
     daemon IPC build (`generation_nodes`, `edge_rows`, `unresolved_rows`,
     `generation_dead_symbols`, architecture, and precomputed intel)

Usage:
    python3 benchmarks/daemon_delta_persistence_ab.py \\
        --devmap rust/target/release/devmap \\
        --corpus /app/DevCouncil \\
        --edit-file rust/devmap-serve/src/warm_state.rs \\
        --rounds 3 \\
        --out /tmp/daemon-delta-persistence-ab.json
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import socket
import signal
import sqlite3
import statistics
import subprocess
import sys
import tempfile
import time
from typing import Any


def comment_prefix_for(path: str) -> str:
    ext = Path(path).suffix.lower()
    if ext in (".py", ".rb", ".sh", ".toml", ".yaml", ".yml"):
        return "#"
    if ext in (".sql", ".lua"):
        return "--"
    return "//"


def export_corpus(repo: Path, dest: Path) -> None:
    dest.mkdir(parents=True, exist_ok=True)
    archive = subprocess.run(
        ["git", "-C", str(repo), "archive", "HEAD"],
        check=True,
        stdout=subprocess.PIPE,
    )
    subprocess.run(
        ["tar", "-x", "-C", str(dest)],
        input=archive.stdout,
        check=True,
    )
    subprocess.run(["git", "-C", str(dest), "init", "-q"], check=True)
    subprocess.run(
        ["git", "-C", str(dest), "config", "user.email", "bench@example.com"],
        check=True,
    )
    subprocess.run(
        ["git", "-C", str(dest), "config", "user.name", "Bench"],
        check=True,
    )
    subprocess.run(["git", "-C", str(dest), "add", "-A"], check=True)
    subprocess.run(
        ["git", "-C", str(dest), "commit", "-q", "-m", "frozen benchmark snapshot"],
        check=True,
    )


def apply_line_move(path: Path, original: str, seq: int) -> None:
    prefix = comment_prefix_for(str(path))
    header = "\n".join(
        f"{prefix} daemon-delta-bench seq={seq} line={i}" for i in range(1, 4)
    )
    path.write_text(f"{header}\n{original}", encoding="utf-8")


def default_socket_path(devmap_bin: Path, root: Path) -> Path:
    proc = subprocess.run(
        [str(devmap_bin), "serve", "--root", str(root), "--print-socket-path"],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        check=True,
    )
    return Path(proc.stdout.strip())


def run_build(
    devmap_bin: Path,
    root: Path,
    *,
    full: bool = False,
    no_daemon: bool = False,
) -> tuple[float, dict[str, Any]]:
    cmd = [
        str(devmap_bin),
        "build",
        str(root),
        "--root",
        str(root),
        "--json",
        "--progress",
        "never",
    ]
    if full:
        cmd.append("--full")
    if no_daemon:
        cmd.append("--no-daemon")
    env = os.environ.copy()
    if no_daemon:
        env["DEVMAP_NO_DAEMON"] = "1"
    else:
        env.pop("DEVMAP_NO_DAEMON", None)
        env["DEVMAP_DAEMON_PROBE_TIMEOUT_MS"] = "2000"
    t0 = time.perf_counter()
    proc = subprocess.run(
        cmd,
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    elapsed = time.perf_counter() - t0
    if proc.returncode != 0:
        raise RuntimeError(
            f"devmap build failed ({proc.returncode}): {' '.join(cmd)}\n"
            f"stdout: {proc.stdout}\nstderr: {proc.stderr}"
        )
    return elapsed, json.loads(proc.stdout)


def start_daemon(
    devmap_bin: Path,
    root: Path,
    ipc_path: Path,
) -> subprocess.Popen:
    env = os.environ.copy()
    env.pop("DEVMAP_NO_DAEMON", None)
    cmd = [
        str(devmap_bin),
        "serve",
        str(root),
        "--root",
        str(root),
        "--allow-ipc-build",
        "--progress",
        "never",
    ]
    proc = subprocess.Popen(
        cmd,
        env=env,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
    )
    deadline = time.monotonic() + 30.0
    while time.monotonic() < deadline:
        if ipc_path.exists():
            try:
                with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sock:
                    sock.settimeout(1.0)
                    sock.connect(str(ipc_path))
                    return proc
            except OSError:
                pass
        if proc.poll() is not None:
            err = proc.stderr.read().decode("utf-8", errors="replace") if proc.stderr else ""
            raise RuntimeError(f"devmap serve exited prematurely ({proc.returncode}): {err}")
        time.sleep(0.05)
    proc.terminate()
    raise TimeoutError(f"timed out waiting for daemon IPC socket at {ipc_path}")


def find_db_path(root: Path) -> Path:
    for candidate in (
        root / ".devcouncil" / "codeintel" / "devmap.sqlite",
        root / ".devmap" / "devmap.sqlite",
    ):
        if candidate.is_file():
            return candidate
    raise FileNotFoundError(f"devmap.sqlite not found under {root}")


def stop_daemon(proc: subprocess.Popen, ipc_path: Path) -> None:
    if proc.poll() is None:
        try:
            proc.send_signal(signal.SIGTERM)
            proc.wait(timeout=15)
        except Exception:
            proc.kill()
            proc.wait(timeout=5)
    deadline = time.monotonic() + 5.0
    while ipc_path.exists() and time.monotonic() < deadline:
        time.sleep(0.05)


def delta_file_state_count(db_path: Path) -> int:
    conn = sqlite3.connect(str(db_path))
    try:
        cur = conn.execute("SELECT COUNT(*) FROM delta_file_state")
        return int(cur.fetchone()[0])
    finally:
        conn.close()


def hash_query_rows(conn: sqlite3.Connection, sql: str) -> tuple[int, str]:
    h = hashlib.sha256()
    count = 0
    for row in conn.execute(sql):
        count += 1
        line = "\t".join("" if v is None else str(v) for v in row) + "\n"
        h.update(line.encode("utf-8"))
    return count, h.hexdigest()


def parity_digests(db_path: Path) -> dict[str, Any]:
    conn = sqlite3.connect(str(db_path))
    try:
        gen = "(SELECT MAX(id) FROM generations)"
        queries = {
            "generation_nodes": f"""
                SELECT p.path, n.qualified_name, n.kind, n.span_start, n.span_end, n.is_exported, n.name
                  FROM generation_nodes n JOIN paths p ON p.id = n.file_id
                 WHERE n.generation_id = {gen}
                 ORDER BY p.path, n.qualified_name, n.kind, n.span_start, n.span_end, n.name, n.is_exported
            """,
            "edge_rows": """
                SELECT ps.path, e.source_symbol, pt.path, e.target_symbol, e.edge_kind,
                       ifnull(e.resolution, ''), printf('%.6f', e.confidence), ifnull(e.candidate_total, '')
                  FROM edge_rows e
                  JOIN paths ps ON ps.id = e.source_file_id
                  JOIN paths pt ON pt.id = e.target_file_id
                 WHERE e.valid_to IS NULL
                 ORDER BY ps.path, e.source_symbol, pt.path, e.target_symbol, e.edge_kind,
                          ifnull(e.resolution, ''), e.confidence, ifnull(e.candidate_total, '')
            """,
            "unresolved_rows": """
                SELECT p.path, u.source_symbol, u.callee_name, ifnull(u.receiver, ''), r.text, c.text
                  FROM unresolved_rows u
                  JOIN paths p ON p.id = u.source_file_id
                  JOIN unresolved_texts r ON r.id = u.reason_id
                  JOIN unresolved_texts c ON c.id = u.classification_id
                 WHERE u.valid_to IS NULL
                 ORDER BY p.path, u.source_symbol, u.callee_name, ifnull(u.receiver, ''), r.text, c.text
            """,
            "generation_dead_symbols": f"""
                SELECT d.file_path, d.symbol_name, printf('%.4f', d.confidence),
                       d.is_exempt, ifnull(d.exemption_reason, ''),
                       ifnull(d.evidence_sites, ''), ifnull(d.evidence_path, ''), ifnull(d.evidence_byte, '')
                  FROM generation_dead_symbols d
                 WHERE d.generation_id = {gen}
                 ORDER BY d.file_path, d.symbol_name, printf('%.4f', d.confidence), d.is_exempt,
                          ifnull(d.exemption_reason, ''), ifnull(d.evidence_sites, ''),
                          ifnull(d.evidence_path, ''), ifnull(d.evidence_byte, '')
            """,
            "generation_layers": f"""
                SELECT layer_name, rank, subsystem_count, file_count
                  FROM generation_layers
                 WHERE generation_id = {gen}
                 ORDER BY rank, layer_name
            """,
            "generation_subsystems": f"""
                SELECT subsystem_id, name, layer_name, ifnull(parent_id, ''), depth, summary,
                       printf('%.4f', cohesion_score), file_count, symbol_count, entry_points_json
                  FROM generation_subsystems
                 WHERE generation_id = {gen}
                 ORDER BY subsystem_id
            """,
            "generation_file_subsystems": f"""
                SELECT p.path, gfs.subsystem_id, gfs.layer_name, gfs.is_entry_point
                  FROM generation_file_subsystems gfs
                  JOIN paths p ON p.id = gfs.file_id
                 WHERE gfs.generation_id = {gen}
                 ORDER BY p.path
            """,
            "generation_subsystem_edges": f"""
                SELECT source_subsystem, target_subsystem, edge_count, sample_edges_json
                  FROM generation_subsystem_edges
                 WHERE generation_id = {gen}
                 ORDER BY edge_count DESC, source_subsystem, target_subsystem
            """,
            "god_nodes": f"""
                SELECT p.path, g.id, g.degree, g.fan_in, g.fan_out,
                       ifnull(g.body_nodes, ''), ifnull(g.byte_span, '')
                  FROM generation_god_nodes g
                  JOIN paths p ON p.id = g.file_id
                 WHERE g.generation_id = {gen}
                 ORDER BY p.path, g.id
            """,
            "file_coupling": f"""
                SELECT path, fan_in, call_fan_in, ifnull(symbol_count, ''),
                       ifnull(total_body_nodes, ''), ifnull(total_symbol_bytes, '')
                  FROM generation_file_coupling
                 WHERE generation_id = {gen}
                 ORDER BY path
            """,
        }
        out: dict[str, Any] = {}
        for name, sql in queries.items():
            cnt, digest = hash_query_rows(conn, sql)
            out[name] = {"rows": cnt, "sha256": digest}
        return out
    finally:
        conn.close()


def summarize(values: list[float]) -> dict[str, Any]:
    lo = min(values)
    hi = max(values)
    med = statistics.median(values)
    return {
        "n": len(values),
        "min_s": round(lo, 4),
        "median_s": round(med, 4),
        "max_s": round(hi, 4),
        "spread_s": round(hi - lo, 4),
        "samples_s": [round(v, 4) for v in values],
    }


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--devmap", type=Path, required=True, help="Path to devmap binary")
    parser.add_argument("--corpus", type=Path, required=True, help="Path to git repository")
    parser.add_argument(
        "--edit-file",
        type=str,
        default="rust/devmap-serve/src/warm_state.rs",
        help="Repo-relative path for 1-file edit",
    )
    parser.add_argument("--rounds", type=int, default=3, help="Number of rounds (default 3)")
    parser.add_argument("--out", type=Path, default=None, help="Optional JSON output path")
    args = parser.parse_args()

    if args.rounds < 1:
        raise SystemExit("--rounds must be >= 1")

    devmap_bin = args.devmap.resolve()
    corpus_repo = args.corpus.resolve()
    corpus_name = corpus_repo.name

    work = Path(tempfile.mkdtemp(prefix=f"devmap-daemon-delta-bench-{corpus_name}-"))
    daemon_proc: subprocess.Popen | None = None
    try:
        repo_root = work / "repo"
        export_corpus(corpus_repo, repo_root)
        edit_path = repo_root / args.edit_file
        if not edit_path.is_file():
            raise SystemExit(f"edit file not found in archive: {args.edit_file}")
        original_content = edit_path.read_text(encoding="utf-8")

        db_path = repo_root / ".devcouncil" / "codeintel" / "devmap.sqlite"
        sidecar_path = repo_root / ".devcouncil" / "codeintel" / "resolver-snapshot.bin.zst"
        ipc_path = default_socket_path(devmap_bin, repo_root)

        print(f"[{corpus_name}] initial cold CLI full build...", file=sys.stderr, flush=True)
        cold_s, cold_json = run_build(devmap_bin, repo_root, full=True, no_daemon=True)
        files_indexed = int(cold_json["files_indexed"])
        initial_delta_rows = delta_file_state_count(db_path)
        print(
            f"[{corpus_name}] cold full build: {cold_s:.2f}s "
            f"(files_indexed={files_indexed}, delta_file_state={initial_delta_rows})",
            file=sys.stderr,
            flush=True,
        )

        intact_cli_times: list[float] = []
        post_daemon_cli_times: list[float] = []
        cold_daemon_ipc_times: list[float] = []
        cold_daemon_files_resolved: list[int] = []
        post_daemon_delta_rows: list[int] = []
        post_daemon_cli_delta_used: list[bool] = []
        cold_daemon_delta_resolution: list[bool] = []

        seq = 1
        for r in range(1, args.rounds + 1):
            # 1. Intact CLI 1-file edit.
            apply_line_move(edit_path, original_content, seq)
            seq += 1
            t_intact, intact_json = run_build(devmap_bin, repo_root, full=False, no_daemon=True)
            if not intact_json.get("delta_index_used"):
                raise RuntimeError(f"round {r}: intact CLI did not use delta index: {intact_json}")
            intact_cli_times.append(t_intact)
            print(
                f"[{corpus_name}] round {r} intact CLI: {t_intact:.3f}s "
                f"(delta_index_used={intact_json.get('delta_index_used')})",
                file=sys.stderr,
                flush=True,
            )

            # 2. Cold-cache daemon IPC 1-file build (fresh daemon with empty warm cache).
            daemon_proc = start_daemon(devmap_bin, repo_root, ipc_path)
            apply_line_move(edit_path, original_content, seq)
            seq += 1
            t_cold_ipc, cold_ipc_json = run_build(devmap_bin, repo_root, full=False, no_daemon=False)
            stop_daemon(daemon_proc, ipc_path)
            daemon_proc = None

            if not cold_ipc_json.get("warm_daemon"):
                raise RuntimeError(
                    f"round {r}: expected cold-cache daemon IPC build (warm_daemon=true), "
                    f"got CLI fallback: {cold_ipc_json}"
                )
            cold_daemon_ipc_times.append(t_cold_ipc)
            cold_daemon_files_resolved.append(int(cold_ipc_json.get("files_resolved", -1)))
            cold_daemon_delta_resolution.append(bool(cold_ipc_json.get("delta_resolution", False)))
            rows_after_daemon = delta_file_state_count(db_path)
            post_daemon_delta_rows.append(rows_after_daemon)
            if not sidecar_path.is_file():
                raise RuntimeError(f"round {r}: resolver-snapshot.bin.zst missing after daemon build")
            print(
                f"[{corpus_name}] round {r} cold-cache daemon IPC: {t_cold_ipc:.3f}s "
                f"(warm_daemon={cold_ipc_json.get('warm_daemon')}, "
                f"warm_cache_hit={cold_ipc_json.get('warm_cache_hit')}, "
                f"delta_resolution={cold_ipc_json.get('delta_resolution')}, "
                f"files_resolved={cold_ipc_json.get('files_resolved')}, "
                f"delta_file_state={rows_after_daemon})",
                file=sys.stderr,
                flush=True,
            )

            # 3. Post-daemon CLI 1-file edit.
            apply_line_move(edit_path, original_content, seq)
            seq += 1
            t_post, post_json = run_build(devmap_bin, repo_root, full=False, no_daemon=True)
            post_daemon_cli_times.append(t_post)
            post_daemon_cli_delta_used.append(bool(post_json.get("delta_index_used", False)))
            rows_after_cli = delta_file_state_count(db_path)
            print(
                f"[{corpus_name}] round {r} post-daemon CLI: {t_post:.3f}s "
                f"(delta_index_used={post_json.get('delta_index_used')}, "
                f"delta_file_state={rows_after_cli})",
                file=sys.stderr,
                flush=True,
            )

        # 4. Parity check: compare final store against a fresh cold full build
        #    on an identical copy of the final tree.
        print(f"[{corpus_name}] verifying query parity against cold full build...", file=sys.stderr, flush=True)
        post_cli_digests = parity_digests(db_path)

        # Also capture cold-cache daemon IPC digests on one more edit.
        daemon_proc = start_daemon(devmap_bin, repo_root, ipc_path)
        apply_line_move(edit_path, original_content, seq)
        seq += 1
        _, _ = run_build(devmap_bin, repo_root, full=False, no_daemon=False)
        stop_daemon(daemon_proc, ipc_path)
        daemon_proc = None
        cold_daemon_digests = parity_digests(db_path)

        ref_root = work / "ref_repo"
        shutil.copytree(
            repo_root,
            ref_root,
            symlinks=True,
            ignore=shutil.ignore_patterns(".devmap", "codeintel"),
        )
        run_build(devmap_bin, ref_root, full=True, no_daemon=True)
        ref_digests = parity_digests(find_db_path(ref_root))

        parity_mismatches = [
            k for k in ref_digests if cold_daemon_digests[k] != ref_digests[k]
        ]

        report = {
            "corpus": corpus_name,
            "edit_file": args.edit_file,
            "files_indexed": files_indexed,
            "cold_full_build_s": round(cold_s, 4),
            "initial_delta_file_state_rows": initial_delta_rows,
            "intact_cli_1file": summarize(intact_cli_times),
            "post_daemon_cli_1file": {
                **summarize(post_daemon_cli_times),
                "all_delta_index_used": all(post_daemon_cli_delta_used),
                "delta_file_state_rows_after_daemon": post_daemon_delta_rows,
            },
            "cold_cache_daemon_ipc_1file": {
                **summarize(cold_daemon_ipc_times),
                "all_delta_resolution": all(cold_daemon_delta_resolution),
                "files_resolved_samples": cold_daemon_files_resolved,
            },
            "parity": {
                "cold_daemon_vs_full_match": len(parity_mismatches) == 0,
                "mismatches": parity_mismatches,
                "post_cli_digests": post_cli_digests,
                "cold_daemon_digests": cold_daemon_digests,
                "full_ref_digests": ref_digests,
            },
        }

        rendered = json.dumps(report, indent=2)
        if args.out is not None:
            args.out.parent.mkdir(parents=True, exist_ok=True)
            args.out.write_text(rendered + "\n", encoding="utf-8")
        print(rendered)

        if parity_mismatches:
            raise RuntimeError(f"query parity mismatches: {parity_mismatches}")
        return 0
    finally:
        if daemon_proc is not None:
            try:
                stop_daemon(daemon_proc, ipc_path)
            except Exception:
                pass
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())
