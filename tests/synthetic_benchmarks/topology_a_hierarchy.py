"""Topology-A: Deep Hierarchy Ladder.

Generates a real 10-level Python class inheritance ladder in a temporary
repository, indexes it with `devmap build`, and queries `devmap trace` to verify:
- Transitive `Extends` heritage walks reach depth 10 from leaf to root.
- Virtual `super()` method dispatch resolves through the full chain.
- Absence of cycle deadlocks.
"""

from __future__ import annotations

from pathlib import Path
import tempfile
from typing import Any, Dict, List, Optional, Tuple

from devmap_runner import build_index, resolve_devmap_bin, run_devmap


class TopologyAHierarchy:
    def __init__(self, depth: int = 10, devmap_bin: Optional[str] = None):
        if depth < 2:
            raise ValueError(f"depth must be >= 2, got {depth}")
        self.depth = depth
        self.devmap_bin = resolve_devmap_bin(devmap_bin)

    def _generate_repo(self, repo_dir: Path) -> None:
        lines: List[str] = [
            '"""Synthetic 10-level inheritance ladder for DevMap hierarchy verification."""',
            "",
        ]
        for lvl in range(self.depth):
            parent = f"(ClassLevel_{lvl - 1})" if lvl > 0 else ""
            lines.append(f"class ClassLevel_{lvl}{parent}:")
            lines.append(f"    def method_lvl_{lvl}(self) -> int:")
            if lvl > 0:
                lines.append(f"        return super().method_lvl_{lvl - 1}() + {lvl}")
            else:
                lines.append("        return 1")
            lines.append("")
            lines.append("    def execute_chain(self) -> int:")
            if lvl > 0:
                lines.append("        return super().execute_chain() + 1")
            else:
                lines.append("        return 0")
            lines.append("")
        (repo_dir / "hierarchy.py").write_text("\n".join(lines), encoding="utf-8")

    @staticmethod
    def _walk_extends(edges: List[Dict[str, Any]], leaf_name: str) -> Tuple[List[str], bool]:
        parent_of: Dict[str, str] = {}
        for edge in edges:
            if edge.get("edge_kind") != "Extends":
                continue
            src = str(edge.get("source_symbol", "")).rsplit("::", 1)[-1]
            dst = str(edge.get("target_symbol", "")).rsplit("::", 1)[-1]
            if src and dst:
                parent_of[src] = dst

        chain: List[str] = []
        visited = set()
        curr: Optional[str] = leaf_name
        while curr:
            if curr in visited:
                return chain, False
            visited.add(curr)
            chain.append(curr)
            curr = parent_of.get(curr)
        return chain, True

    def verify(self) -> Dict[str, Any]:
        leaf = f"ClassLevel_{self.depth - 1}"
        root = "ClassLevel_0"

        with tempfile.TemporaryDirectory(prefix="devmap_topo_a_") as tmp:
            repo_dir = Path(tmp) / "repo"
            repo_dir.mkdir()
            db_path = Path(tmp) / "devmap.sqlite"

            self._generate_repo(repo_dir)
            build_index(repo_dir, db_path, devmap_bin=self.devmap_bin)

            # Query transitive edges from the leaf class across the full depth.
            trace_class = run_devmap(
                [
                    "trace",
                    "--root",
                    str(repo_dir),
                    "--db",
                    str(db_path),
                    "--depth",
                    str(self.depth + 2),
                    "--budget",
                    "50000",
                    "--json",
                    leaf,
                ],
                cwd=repo_dir,
                devmap_bin=self.devmap_bin,
            ).payload
            assert trace_class is not None, "devmap trace returned no JSON payload"
            class_edges = trace_class.get("items")
            assert isinstance(class_edges, list) and class_edges, (
                f"Expected Extends edges from devmap trace {leaf}, got: {trace_class}"
            )

            chain, no_cycles = self._walk_extends(class_edges, leaf)
            assert no_cycles, f"Cycle detected while walking Extends chain from {leaf}"
            assert len(chain) == self.depth, (
                f"Expected {self.depth} hierarchy levels from devmap Extends edges, "
                f"got {len(chain)}: {chain}"
            )
            assert chain[0] == leaf, f"Expected leaf {leaf}, got {chain[0]}"
            assert chain[-1] == root, f"Expected root {root}, got {chain[-1]}"

            # Verify super() virtual dispatch chain from leaf method to root method.
            leaf_method = f"method_lvl_{self.depth - 1}"
            trace_methods = run_devmap(
                [
                    "trace",
                    "--root",
                    str(repo_dir),
                    "--db",
                    str(db_path),
                    "--depth",
                    str(self.depth + 2),
                    "--budget",
                    "50000",
                    "--json",
                    leaf_method,
                ],
                cwd=repo_dir,
                devmap_bin=self.devmap_bin,
            ).payload
            assert trace_methods is not None
            call_edges = [
                e
                for e in trace_methods.get("items", [])
                if e.get("edge_kind") == "Calls"
            ]
            assert len(call_edges) >= self.depth - 1, (
                f"Expected at least {self.depth - 1} super() call edges, got {len(call_edges)}"
            )
            targets = {str(e.get("target_symbol", "")) for e in call_edges}
            assert any(t.endswith("ClassLevel_0.method_lvl_0") for t in targets), (
                f"Expected super() call chain to reach ClassLevel_0.method_lvl_0; targets={sorted(targets)}"
            )

            return {
                "status": "PASS",
                "hierarchy_depth": len(chain),
                "root": chain[-1],
                "leaf": leaf,
                "no_cycles": no_cycles,
                "super_call_edges": len(call_edges),
            }
