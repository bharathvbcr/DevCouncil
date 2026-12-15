"""Topology-B: Dense Namesake Matrix.

Generates 10 Go packages * 50 structs = 500 types, each declaring identical
methods (`Execute`, `Render`, `Validate`, `Close` -> 2,000 namesake methods).
Builds the repository with `devmap build` and queries `devmap deps` to assert:
- Zero false `UniqueGlobal` bindings across namesake methods.
- Untyped calls to namesake methods do not fabricate false edges and report
  a coverage gap (`walk_incomplete`).
- Statically typed receiver calls resolve cleanly to `ReceiverType` (1.0).
"""

from __future__ import annotations

from pathlib import Path
import tempfile
from typing import Any, Dict, List, Optional

from devmap_runner import build_index, resolve_devmap_bin, run_devmap

COMMON_METHODS = ["Execute", "Render", "Validate", "Close"]


class TopologyBNamesakes:
    def __init__(
        self,
        num_packages: int = 10,
        structs_per_pkg: int = 50,
        devmap_bin: Optional[str] = None,
    ):
        self.num_packages = num_packages
        self.structs_per_pkg = structs_per_pkg
        self.devmap_bin = resolve_devmap_bin(devmap_bin)

    def _generate_repo(self, repo_dir: Path) -> None:
        (repo_dir / "go.mod").write_text(
            "module bench.local/namesakes\n\ngo 1.22\n",
            encoding="utf-8",
        )

        for p_idx in range(self.num_packages):
            pkg_name = f"pkg_{p_idx}"
            pkg_dir = repo_dir / pkg_name
            pkg_dir.mkdir(parents=True, exist_ok=True)
            lines: List[str] = [f"package {pkg_name}", ""]
            for s_idx in range(self.structs_per_pkg):
                type_name = f"Type_{s_idx}"
                lines.append(f"type {type_name} struct {{ id int }}")
                for m_idx, method in enumerate(COMMON_METHODS):
                    lines.append(
                        f"func (t *{type_name}) {method}() int {{ return t.id + {m_idx} }}"
                    )
                lines.append("")
            (pkg_dir / "types.go").write_text("\n".join(lines), encoding="utf-8")

        # Driver file with both typed receiver calls and untyped bare namesake calls.
        caller_lines = [
            "package main",
            "",
            'import "bench.local/namesakes/pkg_0"',
            "",
            "func typedCaller() int {",
            "    t := &pkg_0.Type_0{}",
            "    return t.Execute()",
            "}",
            "",
            "func untypedCaller(x any) int {",
            "    a := x.Execute()",
            "    b := x.Render()",
            "    c := x.Validate()",
            "    d := x.Close()",
            "    return a + b + c + d",
            "}",
            "",
        ]
        (repo_dir / "caller.go").write_text("\n".join(caller_lines), encoding="utf-8")

    def verify(self) -> Dict[str, Any]:
        expected_types = self.num_packages * self.structs_per_pkg
        expected_methods = expected_types * len(COMMON_METHODS)

        with tempfile.TemporaryDirectory(prefix="devmap_topo_b_") as tmp:
            repo_dir = Path(tmp) / "repo"
            repo_dir.mkdir()
            db_path = Path(tmp) / "devmap.sqlite"

            self._generate_repo(repo_dir)
            build_index(repo_dir, db_path, devmap_bin=self.devmap_bin)

            # Confirm the index actually extracted all 500 structs + 2,000 methods.
            status = run_devmap(
                ["status", "--root", str(repo_dir), "--db", str(db_path), "--json"],
                cwd=repo_dir,
                devmap_bin=self.devmap_bin,
            ).payload
            assert status is not None
            symbol_count = int(status.get("node_count", 0))
            assert symbol_count >= expected_types + expected_methods, (
                f"Expected at least {expected_types + expected_methods} indexed symbols, "
                f"got {symbol_count} (status={status})"
            )

            # Untyped calls to namesake methods must produce ZERO UniqueGlobal
            # edges and zero fabricated Call edges to any Type_* method.
            untyped_deps = run_devmap(
                [
                    "deps",
                    "--root",
                    str(repo_dir),
                    "--db",
                    str(db_path),
                    "--budget",
                    "50000",
                    "--json",
                    "untypedCaller",
                ],
                cwd=repo_dir,
                devmap_bin=self.devmap_bin,
            ).payload
            assert untyped_deps is not None
            untyped_items = untyped_deps.get("items")
            assert isinstance(untyped_items, list)

            false_unique_globals = [
                edge
                for edge in untyped_items
                if (edge.get("evidence") or {}).get("kind") == "UniqueGlobal"
            ]
            assert len(false_unique_globals) == 0, (
                f"Detected false UniqueGlobal edges for untyped namesake calls: {false_unique_globals}"
            )
            fabricated_calls = [
                edge
                for edge in untyped_items
                if edge.get("edge_kind") == "Calls"
            ]
            assert len(fabricated_calls) == 0, (
                f"Untyped namesake calls fabricated call edges: {fabricated_calls}"
            )
            assert untyped_deps.get("walk_incomplete"), (
                f"Expected walk_incomplete coverage gap for untyped namesake calls, got: {untyped_deps}"
            )

            # Statically typed receiver call must resolve to pkg_0/types.go::Type_0.Execute
            # at ReceiverType (confidence 1.0).
            typed_deps = run_devmap(
                [
                    "deps",
                    "--root",
                    str(repo_dir),
                    "--db",
                    str(db_path),
                    "--budget",
                    "50000",
                    "--json",
                    "typedCaller",
                ],
                cwd=repo_dir,
                devmap_bin=self.devmap_bin,
            ).payload
            assert typed_deps is not None
            typed_calls = [
                edge
                for edge in typed_deps.get("items", [])
                if edge.get("edge_kind") == "Calls"
            ]
            assert any(
                str(edge.get("target_symbol", "")).endswith("pkg_0/types.go::Type_0.Execute")
                and (edge.get("evidence") or {}).get("kind") == "ReceiverType"
                and float(edge.get("confidence", 0.0)) == 1.0
                for edge in typed_calls
            ), f"Expected deterministic ReceiverType call to pkg_0/types.go::Type_0.Execute, got: {typed_calls}"

            return {
                "status": "PASS",
                "total_types": expected_types,
                "total_methods": expected_methods,
                "indexed_symbols": symbol_count,
                "false_unique_globals": len(false_unique_globals),
                "zero_false_unique_globals": len(false_unique_globals) == 0,
            }
