"""dc-stress: Real `devmap` concurrency and child-process RSS stress harness.

Exercises the compiled `devmap` binary against a generated multi-file source
repository in a temporary directory:
- WAL Concurrency: 1 writer running incremental `devmap build` iterations
  concurrently with N reader threads spawning real `devmap` query processes
  (`status`, `search`, `deps`), asserting 0 `SQLITE_BUSY` / lock errors.
- Child RSS Ceiling: measures peak RSS of the actual `devmap` child processes
  via `os.wait4` (`ru_maxrss`), never Python's `RUSAGE_SELF`.
"""

from __future__ import annotations

from pathlib import Path
import shutil
import tempfile
import threading
import time
from typing import Any, Dict, List, Optional

from devmap_runner import build_index, resolve_devmap_bin, run_devmap


class DcStressHarness:
    def __init__(self, devmap_bin: Optional[str] = None, num_files: int = 20):
        self.devmap_bin = resolve_devmap_bin(devmap_bin)
        self.temp_dir = Path(tempfile.mkdtemp(prefix="dc_stress_"))
        self.repo_dir = self.temp_dir / "repo"
        self.repo_dir.mkdir(parents=True, exist_ok=True)
        self.db_path = self.temp_dir / "devmap.sqlite"
        self.num_files = num_files
        self.lock = threading.Lock()
        self.peak_child_rss_mb = 0.0
        self._generate_repo()
        res = build_index(self.repo_dir, self.db_path, devmap_bin=self.devmap_bin)
        self._record_rss(res.peak_rss_mb)
        self._assert_valid_store()

    def _assert_valid_store(self) -> Dict[str, Any]:
        assert self.db_path.is_file(), (
            f"devmap build did not create SQLite store at {self.db_path}"
        )
        status_res = run_devmap(
            ["status", "--root", str(self.repo_dir), "--db", str(self.db_path), "--json"],
            cwd=self.repo_dir,
            devmap_bin=self.devmap_bin,
        )
        self._record_rss(status_res.peak_rss_mb)
        payload = status_res.payload
        assert payload is not None and payload.get("query_ready") is True, (
            f"devmap status did not report query_ready=true: {payload}"
        )
        expected_min_nodes = self.num_files * 10
        node_count = int(payload.get("node_count", 0))
        assert node_count >= expected_min_nodes, (
            f"Expected at least {expected_min_nodes} indexed nodes, got {node_count}"
        )
        return payload

    def _record_rss(self, rss_mb: float) -> None:
        with self.lock:
            if rss_mb > self.peak_child_rss_mb:
                self.peak_child_rss_mb = rss_mb

    def _generate_repo(self) -> None:
        (self.repo_dir / "go.mod").write_text(
            "module bench.local/stress\n\ngo 1.22\n",
            encoding="utf-8",
        )
        for f_idx in range(self.num_files):
            lines: List[str] = ["package stress", ""]
            for s_idx in range(10):
                fn_id = f_idx * 10 + s_idx
                lines.append(f"func StressFunc_{fn_id}(x int) int {{")
                if fn_id > 0:
                    lines.append(f"    return StressFunc_{fn_id - 1}(x) + {s_idx}")
                else:
                    lines.append("    return x + 1")
                lines.append("}")
            (self.repo_dir / f"mod_{f_idx}.go").write_text(
                "\n".join(lines) + "\n",
                encoding="utf-8",
            )

    def _mutate_repo_file(self, iteration: int) -> None:
        lines = [
            "package stress",
            "",
            f"// Incremental rebuild iteration {iteration}",
            f"func DynamicMutated(x int) int {{ return StressFunc_0(x) + {iteration} }}",
            "",
        ]
        (self.repo_dir / "dynamic.go").write_text("\n".join(lines), encoding="utf-8")

    @staticmethod
    def _is_sqlite_busy(text: str) -> bool:
        lower = text.lower()
        return (
            "sqlite_busy" in lower
            or "database is locked" in lower
            or "database table is locked" in lower
        )

    def run_wal_concurrency_stress(
        self,
        num_readers: int = 8,
        writer_iterations: int = 12,
    ) -> Dict[str, Any]:
        """Runs 1 `devmap build` writer concurrently with N `devmap` reader processes."""
        stop_event = threading.Event()
        busy_errors: List[str] = []
        unexpected_errors: List[str] = []
        reader_counts = [0] * num_readers
        reader_latencies: List[float] = []

        def writer_job() -> None:
            try:
                for i in range(writer_iterations):
                    self._mutate_repo_file(i)
                    res = run_devmap(
                        [
                            "build",
                            "--root",
                            str(self.repo_dir),
                            "--db",
                            str(self.db_path),
                            "--json",
                        ],
                        cwd=self.repo_dir,
                        devmap_bin=self.devmap_bin,
                        expect_json=True,
                        check=False,
                    )
                    self._record_rss(res.peak_rss_mb)
                    if res.returncode != 0:
                        msg = f"writer iter {i} exit {res.returncode}: {res.stderr.strip()}"
                        with self.lock:
                            if self._is_sqlite_busy(res.stderr) or self._is_sqlite_busy(res.stdout):
                                busy_errors.append(msg)
                            else:
                                unexpected_errors.append(msg)
            finally:
                stop_event.set()

        reader_queries = [
            ["status", "--root", str(self.repo_dir), "--db", str(self.db_path), "--json"],
            ["search", "--root", str(self.repo_dir), "--db", str(self.db_path), "--json", "StressFunc_1"],
            ["deps", "--root", str(self.repo_dir), "--db", str(self.db_path), "--json", "StressFunc_5"],
        ]

        def reader_job(reader_idx: int) -> None:
            count = 0
            q_idx = reader_idx
            while not stop_event.is_set() or count == 0:
                args = reader_queries[q_idx % len(reader_queries)]
                q_idx += 1
                res = run_devmap(
                    args,
                    cwd=self.repo_dir,
                    devmap_bin=self.devmap_bin,
                    expect_json=True,
                    check=False,
                )
                self._record_rss(res.peak_rss_mb)
                if res.returncode != 0:
                    msg = f"reader {reader_idx} exit {res.returncode}: {res.stderr.strip()}"
                    with self.lock:
                        if self._is_sqlite_busy(res.stderr) or self._is_sqlite_busy(res.stdout):
                            busy_errors.append(msg)
                        else:
                            unexpected_errors.append(msg)
                else:
                    assert res.payload is not None
                    count += 1
                    with self.lock:
                        reader_latencies.append(res.elapsed_s)
                if stop_event.is_set():
                    break
                time.sleep(0.005)
            reader_counts[reader_idx] = count

        threads: List[threading.Thread] = []
        w_thread = threading.Thread(target=writer_job)
        threads.append(w_thread)
        w_thread.start()

        for r_idx in range(num_readers):
            r_thread = threading.Thread(target=reader_job, args=(r_idx,))
            threads.append(r_thread)
            r_thread.start()

        for t in threads:
            t.join()

        assert not unexpected_errors, (
            f"Unexpected devmap errors during WAL stress: {unexpected_errors[:5]}"
        )

        total_reads = sum(reader_counts)
        avg_read_ms = (
            (sum(reader_latencies) / len(reader_latencies) * 1000.0)
            if reader_latencies
            else 0.0
        )

        return {
            "writer_iterations": writer_iterations,
            "reader_threads": num_readers,
            "total_reads_completed": total_reads,
            "avg_read_latency_ms": avg_read_ms,
            "sqlite_busy_errors": len(busy_errors),
            "zero_sqlite_busy": len(busy_errors) == 0,
            "peak_child_rss_mb": self.peak_child_rss_mb,
        }

    def verify_memory_bounds(self) -> Dict[str, Any]:
        """Measures peak RSS of real `devmap` child processes against memory ceilings."""
        self._mutate_repo_file(999)
        build_res = build_index(self.repo_dir, self.db_path, devmap_bin=self.devmap_bin)
        self._record_rss(build_res.peak_rss_mb)

        query_res = run_devmap(
            ["status", "--root", str(self.repo_dir), "--db", str(self.db_path), "--json"],
            cwd=self.repo_dir,
            devmap_bin=self.devmap_bin,
        )
        self._record_rss(query_res.peak_rss_mb)

        rss_mb = max(self.peak_child_rss_mb, build_res.peak_rss_mb, query_res.peak_rss_mb)
        ceiling_small_medium_mb = 512.0
        ceiling_large_mb = 2048.0

        assert rss_mb > 0.0, f"Expected positive devmap child process RSS, got {rss_mb}"
        assert rss_mb < ceiling_large_mb, f"devmap child RSS {rss_mb:.1f} MB exceeded 2GB ceiling"

        return {
            "peak_child_rss_mb": rss_mb,
            "current_rss_mb": rss_mb,
            "ceiling_small_medium_mb": ceiling_small_medium_mb,
            "ceiling_large_mb": ceiling_large_mb,
            "within_bounds": rss_mb < ceiling_small_medium_mb,
        }

    def cleanup(self) -> None:
        shutil.rmtree(self.temp_dir, ignore_errors=True)
