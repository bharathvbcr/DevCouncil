"""Topology-C: Interface & Protocol Fan-Out.

Generates Go interfaces and concrete implementations in a temporary repository,
builds the index with `devmap build`, and queries `devmap deps` to assert real
DevMap behavior for `DISPATCH_FANOUT_CAP = 16` (`gotypes.rs:L55` and
`resolve_all.rs:L2600`):
- When an interface has <= 16 concrete implementers (control interface with 16),
  `devmap` emits exactly 16 `Dispatch` call edges.
- When an interface exceeds `DISPATCH_FANOUT_CAP` (5 interfaces with 20
  implementers each), `devmap` suppresses all `Dispatch` edges (0 emitted)
  instead of truncating to 16 and records the site as unresolved (`walk_incomplete`).
"""

from __future__ import annotations

from pathlib import Path
import tempfile
from typing import Any, Dict, List, Optional

from devmap_runner import build_index, resolve_devmap_bin, run_devmap

DISPATCH_FANOUT_CAP = 16


class TopologyCFanout:
    def __init__(
        self,
        num_interfaces: int = 5,
        impls_per_interface: int = 20,
        devmap_bin: Optional[str] = None,
    ):
        self.num_interfaces = num_interfaces
        self.impls_per_interface = impls_per_interface
        self.devmap_bin = resolve_devmap_bin(devmap_bin)

    def _generate_repo(self, repo_dir: Path) -> None:
        (repo_dir / "go.mod").write_text(
            "module bench.local/fanout\n\ngo 1.22\n",
            encoding="utf-8",
        )

        lines: List[str] = ["package fanout", ""]

        # Control interface with exactly DISPATCH_FANOUT_CAP (16) implementers.
        lines.append("type IControlAtCap interface {")
        lines.append("    ProcessControl() int")
        lines.append("}")
        lines.append("")
        for k in range(DISPATCH_FANOUT_CAP):
            lines.append(f"type ControlImpl_{k} struct {{}}")
            lines.append(
                f"func (c *ControlImpl_{k}) ProcessControl() int {{ return {k} }}"
            )
        lines.append("")
        lines.append("func DispatchAtCap(p IControlAtCap) int {")
        lines.append("    return p.ProcessControl()")
        lines.append("}")
        lines.append("")

        # Over-cap interfaces: each uses a distinct method name so Go structural
        # typing binds each interface only to its own implementer set.
        for i in range(self.num_interfaces):
            iface = f"IProcessor_{i}"
            method = f"Process_{i}"
            lines.append(f"type {iface} interface {{")
            lines.append(f"    {method}() int")
            lines.append("}")
            lines.append("")
            for k in range(self.impls_per_interface):
                impl = f"ConcreteProcessor_{i}_{k}"
                lines.append(f"type {impl} struct {{}}")
                lines.append(f"func (c *{impl}) {method}() int {{ return {i * 100 + k} }}")
            lines.append("")
            lines.append(f"func DispatchOver_{i}(p {iface}) int {{")
            lines.append(f"    return p.{method}()")
            lines.append("}")
            lines.append("")

        (repo_dir / "fanout.go").write_text("\n".join(lines), encoding="utf-8")

    def verify(self) -> Dict[str, Any]:
        with tempfile.TemporaryDirectory(prefix="devmap_topo_c_") as tmp:
            repo_dir = Path(tmp) / "repo"
            repo_dir.mkdir()
            db_path = Path(tmp) / "devmap.sqlite"

            self._generate_repo(repo_dir)
            build_index(repo_dir, db_path, devmap_bin=self.devmap_bin)

            # 1. Verify control interface at exactly DISPATCH_FANOUT_CAP emits 16 Dispatch edges.
            at_cap_resp = run_devmap(
                [
                    "deps",
                    "--root",
                    str(repo_dir),
                    "--db",
                    str(db_path),
                    "--budget",
                    "50000",
                    "--json",
                    "DispatchAtCap",
                ],
                cwd=repo_dir,
                devmap_bin=self.devmap_bin,
            ).payload
            assert at_cap_resp is not None
            at_cap_dispatch = [
                edge
                for edge in at_cap_resp.get("items", [])
                if (edge.get("evidence") or {}).get("kind") == "Dispatch"
            ]
            assert len(at_cap_dispatch) == DISPATCH_FANOUT_CAP, (
                f"Expected exactly {DISPATCH_FANOUT_CAP} Dispatch edges at the cap, "
                f"got {len(at_cap_dispatch)}"
            )

            # 2. Verify each over-cap interface (20 > 16) suppresses Dispatch edges.
            suppressed_counts: List[int] = []
            for i in range(self.num_interfaces):
                over_resp = run_devmap(
                    [
                        "deps",
                        "--root",
                        str(repo_dir),
                        "--db",
                        str(db_path),
                        "--budget",
                        "50000",
                        "--json",
                        f"DispatchOver_{i}",
                    ],
                    cwd=repo_dir,
                    devmap_bin=self.devmap_bin,
                ).payload
                assert over_resp is not None
                dispatch_edges = [
                    edge
                    for edge in over_resp.get("items", [])
                    if (edge.get("evidence") or {}).get("kind") == "Dispatch"
                ]
                if self.impls_per_interface > DISPATCH_FANOUT_CAP:
                    assert len(dispatch_edges) == 0, (
                        f"Interface IProcessor_{i} has {self.impls_per_interface} > "
                        f"{DISPATCH_FANOUT_CAP} impls; real DevMap must suppress Dispatch edges "
                        f"(expected 0, got {len(dispatch_edges)})"
                    )
                    assert over_resp.get("walk_incomplete"), (
                        f"Expected walk_incomplete for over-cap DispatchOver_{i}, got: {over_resp}"
                    )
                else:
                    assert len(dispatch_edges) == self.impls_per_interface
                suppressed_counts.append(len(dispatch_edges))

            return {
                "status": "PASS",
                "interfaces_tested": self.num_interfaces,
                "impls_per_interface": self.impls_per_interface,
                "fanout_cap_enforced": DISPATCH_FANOUT_CAP,
                "at_cap_dispatch_edges": len(at_cap_dispatch),
                "over_cap_dispatch_edges_per_call": suppressed_counts[0] if suppressed_counts else 0,
                "over_cap_suppressed": all(c == 0 for c in suppressed_counts),
            }
