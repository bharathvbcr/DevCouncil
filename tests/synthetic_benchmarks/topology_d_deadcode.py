"""Topology-D: Dead-Code Island & Cluster.

Generates a real Go library package containing:
- Live application graph: 20 exported entrypoints calling 50 unexported live
  service functions and an internal live holder type.
- Exactly 100 unexported dead symbols across four distinct topology patterns:
  - Pattern 1: 40 isolated, unexported leaf functions.
  - Pattern 2: 10 mutually recursive function pairs (20 symbols: a <-> b).
  - Pattern 3: 10 unreferenced unexported structs + 10 unreferenced unexported
    methods (20 symbols).
  - Pattern 4: 20 unexported functions in an isolated private ring cluster.

Builds the repository with `devmap build` and runs `devmap dead --json` to
verify 1.0 precision, 1.0 recall, mutual recursion detection, and isolated
cluster detection.
"""

from __future__ import annotations

from pathlib import Path
import tempfile
from typing import Any, Dict, List, Optional, Set

from devmap_runner import build_index, resolve_devmap_bin, run_devmap


class TopologyDDeadcode:
    def __init__(self, devmap_bin: Optional[str] = None):
        self.devmap_bin = resolve_devmap_bin(devmap_bin)
        self.ground_truth_live: Set[str] = set()
        self.ground_truth_dead: Set[str] = set()
        self.mutual_recursion_symbols: Set[str] = set()
        self.cluster_symbols: Set[str] = set()
        self._init_ground_truth()

    def _init_ground_truth(self) -> None:
        for i in range(20):
            self.ground_truth_live.add(f"LiveEntry{i}")
        for i in range(50):
            self.ground_truth_live.add(f"liveService{i}")
        self.ground_truth_live.add("liveInternalHolder")

        # Pattern 1: 40 isolated unexported leaf functions
        for i in range(40):
            self.ground_truth_dead.add(f"deadLeaf{i}")

        # Pattern 2: 10 mutually recursive pairs (20 symbols)
        for i in range(10):
            sym_a = f"deadRecA{i}"
            sym_b = f"deadRecB{i}"
            self.ground_truth_dead.add(sym_a)
            self.ground_truth_dead.add(sym_b)
            self.mutual_recursion_symbols.add(sym_a)
            self.mutual_recursion_symbols.add(sym_b)

        # Pattern 3: 10 unreferenced unexported structs, their 10 unread fields,
        # and 10 unreferenced methods (30 symbols). A field is a symbol of its
        # own since #332, and nothing reads `v` of a struct nothing names.
        for i in range(10):
            self.ground_truth_dead.add(f"deadStruct{i}")
            self.ground_truth_dead.add(f"deadStruct{i}.v")
        for i in range(10):
            self.ground_truth_dead.add(f"liveInternalHolder.deadMethod{i}")

        # Pattern 4: 20 symbols in an isolated private ring cluster
        for i in range(20):
            sym = f"deadCluster{i}"
            self.ground_truth_dead.add(sym)
            self.cluster_symbols.add(sym)

    def _generate_repo(self, repo_dir: Path) -> None:
        (repo_dir / "go.mod").write_text(
            "module bench.local/deadcode\n\ngo 1.22\n",
            encoding="utf-8",
        )

        # Live application graph in live.go
        live_lines: List[str] = [
            "package app",
            "",
            "type liveInternalHolder struct { val int }",
            "",
        ]
        # Map each entrypoint i to services where s % 20 == i
        for i in range(20):
            callees = [f"liveService{s}()" for s in range(50) if s % 20 == i]
            expr = " + ".join(callees) if callees else "0"
            live_lines.append(f"func LiveEntry{i}() int {{ return {expr} }}")
        live_lines.append("")
        for s in range(50):
            if s == 0:
                live_lines.append(
                    "func liveService0() int { h := &liveInternalHolder{val: 1}; return h.val }"
                )
            else:
                live_lines.append(f"func liveService{s}() int {{ return {s} }}")
        live_lines.append("")
        (repo_dir / "live.go").write_text("\n".join(live_lines), encoding="utf-8")

        # Dead islands and clusters in dead.go
        dead_lines: List[str] = ["package app", ""]

        # Pattern 1: 40 isolated unexported leaf functions
        for i in range(40):
            dead_lines.append(f"func deadLeaf{i}() int {{ return {100 + i} }}")
        dead_lines.append("")

        # Pattern 2: 10 mutually recursive pairs
        for i in range(10):
            dead_lines.append(
                f"func deadRecA{i}(n int) int {{ if n <= 0 {{ return 0 }}; return deadRecB{i}(n - 1) }}"
            )
            dead_lines.append(
                f"func deadRecB{i}(n int) int {{ if n <= 0 {{ return 0 }}; return deadRecA{i}(n - 1) }}"
            )
        dead_lines.append("")

        # Pattern 3: 10 unreferenced structs + 10 unreferenced methods on liveInternalHolder
        for i in range(10):
            dead_lines.append(f"type deadStruct{i} struct {{ v int }}")
        for i in range(10):
            dead_lines.append(
                f"func (h *liveInternalHolder) deadMethod{i}() int {{ return h.val + {i} }}"
            )
        dead_lines.append("")

        # Pattern 4: 20-node isolated private ring cluster
        for i in range(20):
            nxt = (i + 1) % 20
            dead_lines.append(
                f"func deadCluster{i}(n int) int {{ if n <= 0 {{ return {i} }}; return deadCluster{nxt}(n - 1) }}"
            )
        dead_lines.append("")

        (repo_dir / "dead.go").write_text("\n".join(dead_lines), encoding="utf-8")

    def verify(self) -> Dict[str, Any]:
        assert len(self.ground_truth_dead) == 110

        with tempfile.TemporaryDirectory(prefix="devmap_topo_d_") as tmp:
            repo_dir = Path(tmp) / "repo"
            repo_dir.mkdir()
            db_path = Path(tmp) / "devmap.sqlite"

            self._generate_repo(repo_dir)
            build_index(repo_dir, db_path, devmap_bin=self.devmap_bin)

            resp = run_devmap(
                [
                    "dead",
                    "--root",
                    str(repo_dir),
                    "--db",
                    str(db_path),
                    "--budget",
                    "100000",
                    "--max-json-bytes",
                    "1048576",
                    "--json",
                ],
                cwd=repo_dir,
                devmap_bin=self.devmap_bin,
            ).payload
            assert resp is not None
            assert resp.get("truncated") is False, f"devmap dead output truncated: {resp}"

            single_dead: Set[str] = {
                str(item["symbol_name"])
                for item in resp.get("items", [])
                if not item.get("is_exempt", False)
            }

            cluster_dead: Set[str] = set()
            for cluster in resp.get("dead_clusters", []):
                for member in cluster.get("members", []):
                    short = str(member).rsplit("::", 1)[-1]
                    cluster_dead.add(short)

            dead_computed = single_dead | cluster_dead

            tp = len(dead_computed & self.ground_truth_dead)
            fp_set = dead_computed - self.ground_truth_dead
            fn_set = self.ground_truth_dead - dead_computed
            fp = len(fp_set)
            fn = len(fn_set)

            precision = tp / (tp + fp) if (tp + fp) > 0 else 0.0
            recall = tp / (tp + fn) if (tp + fn) > 0 else 0.0

            assert precision == 1.0, f"False positive dead symbols ({fp}): {sorted(fp_set)}"
            assert recall == 1.0, f"False negative dead symbols ({fn}): {sorted(fn_set)}"
            assert dead_computed == self.ground_truth_dead

            # Verify zero live symbols leaked into dead findings.
            live_leaks = dead_computed & self.ground_truth_live
            assert not live_leaks, f"Live symbols falsely flagged as dead: {sorted(live_leaks)}"

            # Specifically verify mutual recursion pairs and isolated cluster were caught by dead_clusters.
            mutual_rec_handled = self.mutual_recursion_symbols.issubset(cluster_dead)
            clusters_handled = self.cluster_symbols.issubset(cluster_dead)
            assert mutual_rec_handled, (
                f"Mutual recursion symbols missing from dead_clusters: "
                f"{sorted(self.mutual_recursion_symbols - cluster_dead)}"
            )
            assert clusters_handled, (
                f"Isolated cluster symbols missing from dead_clusters: "
                f"{sorted(self.cluster_symbols - cluster_dead)}"
            )

            return {
                "status": "PASS",
                "total_symbols": len(self.ground_truth_live) + len(self.ground_truth_dead),
                "dead_symbols_count": len(dead_computed),
                "precision": precision,
                "recall": recall,
                "mutual_recursion_handled": mutual_rec_handled,
                "clusters_handled": clusters_handled,
            }
