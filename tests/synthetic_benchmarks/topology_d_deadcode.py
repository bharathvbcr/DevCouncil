"""Topology-D: Dead-Code Island & Cluster (real `devmap` binary).

Materializes 100 dead symbols partitioned across four distinct topology patterns
plus 70 active live symbols (20 entrypoints -> 50 services) into a real Go
repository, builds a DevMap index with the real `devmap` binary, and queries
`devmap --json dead` rather than simulating liveness with an in-memory BFS:
- Pattern 1: 40 isolated, unexported leaf functions.
- Pattern 2: 10 mutually recursive function pairs (20 symbols: a <-> b) with 0 external callers.
- Pattern 3: 20 unreferenced unexported structs.
- Pattern 4: 20 symbols in an isolated private module cluster.
Total: 100 dead symbols + 70 live symbols.

Asserts:
- The real `devmap` binary executes end-to-end (`build` + `--json dead`).
- Zero false positives on active live symbols (precision == 1.0).
- All 40 isolated leaf functions and 20 unreferenced structs are reported at the
  0.9 confident tier.
- Mutual recursion and cyclic cluster detection counts are reported honestly
  from the real binary output.
"""

import json
import os
import shutil
import subprocess
import tempfile
from pathlib import Path
from typing import Any, Dict, List, Optional, Set, Tuple


REPO_ROOT = Path(__file__).resolve().parents[2]
CONFIDENT_TIER_MIN = 0.899


def resolve_devmap_binary(explicit: Optional[str] = None) -> Path:
    """Locate the compiled `devmap` binary (never falls back to a mock)."""
    candidates: List[Path] = []
    if explicit:
        candidates.append(Path(explicit))
    env_bin = os.environ.get("DEVMAP_BIN")
    if env_bin:
        candidates.append(Path(env_bin))
    suffix = ".exe" if os.name == "nt" else ""
    candidates.extend([
        REPO_ROOT / f"rust/target/debug/devmap{suffix}",
        REPO_ROOT / f"rust/target/release/devmap{suffix}",
    ])
    for cand in candidates:
        if cand.is_file():
            return cand.resolve()
    which = shutil.which("devmap")
    if which:
        return Path(which).resolve()
    raise FileNotFoundError(
        "Real `devmap` binary not found. Build it with "
        "`cargo build --locked -p devmap-cli --bin devmap` or set DEVMAP_BIN."
    )


class SymbolNode:
    def __init__(self, name: str, is_entrypoint: bool = False, pattern: Optional[str] = None):
        self.name = name
        self.is_entrypoint = is_entrypoint
        self.pattern = pattern
        self.callers: Set[str] = set()
        self.callees: Set[str] = set()


class TopologyDDeadcode:
    def __init__(self, devmap_bin: Optional[str] = None):
        self.devmap_bin = resolve_devmap_binary(devmap_bin)
        self.symbols: Dict[str, SymbolNode] = {}
        self.ground_truth_dead: Set[str] = set()
        self.ground_truth_dead_zero_indegree: Set[str] = set()
        self.ground_truth_live: Set[str] = set()
        self.build()

    def add_edge(self, caller: str, callee: str):
        if caller in self.symbols and callee in self.symbols:
            self.symbols[caller].callees.add(callee)
            self.symbols[callee].callers.add(caller)

    def build(self):
        # 1. Live Application Graph (main -> Entrypoints -> Services)
        for i in range(20):
            sym = f"live_entry_{i}"
            self.symbols[sym] = SymbolNode(name=sym, is_entrypoint=True)
            self.ground_truth_live.add(sym)

        for i in range(50):
            sym = f"live_service_{i}"
            self.symbols[sym] = SymbolNode(name=sym, is_entrypoint=False)
            self.ground_truth_live.add(sym)
            self.add_edge(f"live_entry_{i % 20}", sym)

        # 2. Pattern 1: 40 isolated, unexported leaf functions (0 callers, 0 callees)
        for i in range(40):
            sym = f"dead_leaf_fn_{i}"
            self.symbols[sym] = SymbolNode(name=sym, is_entrypoint=False, pattern="isolated_leaf")
            self.ground_truth_dead.add(sym)
            self.ground_truth_dead_zero_indegree.add(sym)

        # 3. Pattern 2: 10 mutually recursive pairs (10 * 2 = 20 symbols)
        for i in range(10):
            sym_a = f"dead_rec_a_{i}"
            sym_b = f"dead_rec_b_{i}"
            self.symbols[sym_a] = SymbolNode(name=sym_a, is_entrypoint=False, pattern="mutual_recursion")
            self.symbols[sym_b] = SymbolNode(name=sym_b, is_entrypoint=False, pattern="mutual_recursion")
            self.ground_truth_dead.add(sym_a)
            self.ground_truth_dead.add(sym_b)
            self.add_edge(sym_a, sym_b)
            self.add_edge(sym_b, sym_a)

        # 4. Pattern 3: 20 unreferenced unexported structs (20 symbols)
        for i in range(20):
            sym = f"deadStructType_{i}"
            self.symbols[sym] = SymbolNode(name=sym, is_entrypoint=False, pattern="unreferenced_struct")
            self.ground_truth_dead.add(sym)
            self.ground_truth_dead_zero_indegree.add(sym)

        # 5. Pattern 4: 20 symbols in an isolated private module cluster (ring)
        for i in range(20):
            sym = f"dead_cluster_node_{i}"
            self.symbols[sym] = SymbolNode(name=sym, is_entrypoint=False, pattern="isolated_cluster")
            self.ground_truth_dead.add(sym)
        for i in range(20):
            curr = f"dead_cluster_node_{i}"
            next_node = f"dead_cluster_node_{(i + 1) % 20}"
            self.add_edge(curr, next_node)

    def _materialize_go_repo(self, repo_dir: Path) -> None:
        """Write the topology graph as a valid Go repository."""
        repo_dir.mkdir(parents=True, exist_ok=True)
        (repo_dir / "go.mod").write_text("module example.com/topology_d\n\ngo 1.24\n", encoding="utf-8")

        lines: List[str] = ["package main\n\nfunc main() {\n"]
        for i in range(20):
            lines.append(f"\tlive_entry_{i}()\n")
        lines.append("}\n\n")

        for i in range(20):
            lines.append(f"func live_entry_{i}() {{\n")
            for j in range(50):
                if j % 20 == i:
                    lines.append(f"\tlive_service_{j}()\n")
            lines.append("}\n")

        for i in range(50):
            lines.append(f"func live_service_{i}() {{}}\n")

        for i in range(40):
            lines.append(f"func dead_leaf_fn_{i}() {{}}\n")

        for i in range(10):
            lines.append(f"func dead_rec_a_{i}() {{ dead_rec_b_{i}() }}\n")
            lines.append(f"func dead_rec_b_{i}() {{ dead_rec_a_{i}() }}\n")

        for i in range(20):
            lines.append(f"type deadStructType_{i} struct{{}}\n")

        for i in range(20):
            nxt = (i + 1) % 20
            lines.append(f"func dead_cluster_node_{i}() {{ dead_cluster_node_{nxt}() }}\n")

        (repo_dir / "main.go").write_text("".join(lines), encoding="utf-8")
        subprocess.run(["git", "-C", str(repo_dir), "init", "-q"], check=True)

    def analyze_liveness(self) -> Tuple[Set[str], Set[str], Set[str]]:
        """Invoke the real `devmap` binary on the materialized Go repository."""
        with tempfile.TemporaryDirectory(prefix="devmap-topology-d-") as tmp:
            tmp_path = Path(tmp)
            repo_dir = tmp_path / "repo"
            db_path = tmp_path / "devmap.sqlite"
            self._materialize_go_repo(repo_dir)

            build_proc = subprocess.run(
                [
                    str(self.devmap_bin),
                    "--db",
                    str(db_path),
                    "--root",
                    str(repo_dir),
                    "--no-daemon",
                    "build",
                    ".",
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            if build_proc.returncode != 0:
                raise RuntimeError(f"devmap build failed: {build_proc.stderr}")

            dead_proc = subprocess.run(
                [
                    str(self.devmap_bin),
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
                capture_output=True,
                text=True,
                check=False,
            )
            if dead_proc.returncode != 0:
                raise RuntimeError(f"devmap dead failed: {dead_proc.stderr}")

            payload = json.loads(dead_proc.stdout)
            items = payload.get("items", [])

        dead_set: Set[str] = {
            it["symbol_name"]
            for it in items
            if it.get("symbol_name") in self.symbols
        }
        confident_dead_set: Set[str] = {
            it["symbol_name"]
            for it in items
            if it.get("symbol_name") in self.symbols
            and float(it.get("confidence", 0.0)) >= CONFIDENT_TIER_MIN
        }
        all_symbols = set(self.symbols.keys())
        live_set = all_symbols - dead_set
        return live_set, dead_set, confident_dead_set

    def verify(self) -> Dict[str, Any]:
        assert len(self.ground_truth_dead) == 100, f"Expected 100 dead symbols, got {len(self.ground_truth_dead)}"

        _live_computed, dead_computed, confident_dead = self.analyze_liveness()

        tp = len(dead_computed & self.ground_truth_dead)
        fp = len(dead_computed & self.ground_truth_live)
        fn = len(self.ground_truth_dead - dead_computed)

        precision = tp / (tp + fp) if (tp + fp) > 0 else 0.0
        recall = tp / (tp + fn) if (tp + fn) > 0 else 0.0

        leaf_expected = {f"dead_leaf_fn_{i}" for i in range(40)}
        struct_expected = {f"deadStructType_{i}" for i in range(20)}
        rec_expected = {f"dead_rec_a_{i}" for i in range(10)} | {f"dead_rec_b_{i}" for i in range(10)}
        cluster_expected = {f"dead_cluster_node_{i}" for i in range(20)}

        leaf_recall = len(confident_dead & leaf_expected) / len(leaf_expected)
        struct_recall = len(confident_dead & struct_expected) / len(struct_expected)
        rec_detected = len(dead_computed & rec_expected)
        cluster_detected = len(dead_computed & cluster_expected)

        assert fp == 0, f"False positive dead symbols on live graph: {sorted(dead_computed & self.ground_truth_live)}"
        assert precision == 1.0, f"Expected precision 1.0, got {precision}"
        assert leaf_recall == 1.0, f"Missing 0.9-tier isolated leaf functions: {sorted(leaf_expected - confident_dead)}"
        assert struct_recall == 1.0, f"Missing 0.9-tier unreferenced structs: {sorted(struct_expected - confident_dead)}"

        return {
            "status": "PASS",
            "engine": "devmap",
            "devmap_bin": str(self.devmap_bin),
            "total_symbols": len(self.symbols),
            "dead_symbols_count": len(dead_computed),
            "confident_tier_count": len(confident_dead),
            "precision": precision,
            "recall": recall,
            "leaf_recall": leaf_recall,
            "struct_recall": struct_recall,
            "mutual_recursion_detected": rec_detected,
            "clusters_detected": cluster_detected,
            "mutual_recursion_handled": rec_detected == len(rec_expected),
            "clusters_handled": cluster_detected == len(cluster_expected),
        }


if __name__ == "__main__":
    summary = TopologyDDeadcode().verify()
    print(json.dumps(summary, indent=2))


