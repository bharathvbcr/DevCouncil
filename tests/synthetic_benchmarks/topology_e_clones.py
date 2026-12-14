"""Topology-E: Clone Matrix & Noise Suppression.

Generates a real Python source repository containing:
- 20 Type-1 exact duplicate pairs across two directories (`exact_a/`, `exact_b/`),
  each well above `MIN_SIGNATURE_NODES = 32` (`clonesig.rs:L56`), with comments
  added in the copy to verify comment immunity.
- 20 Type-2 structural duplicate pairs with renamed identifiers and distinct
  literals, each with a distinct AST shape well above `MIN_SIGNATURE_NODES = 32`.
- 50 trivial getters/accessors with AST node count < `MIN_SIGNATURE_NODES = 32`.

Builds the repository with `devmap build` and queries `devmap clones --json` to
verify 1.0 Type-1 recall, 1.0 Type-2 recall, and 0.0 trivial noise floor.
"""

from __future__ import annotations

from pathlib import Path
import tempfile
from typing import Any, Dict, List, Optional, Set, Tuple

from devmap_runner import build_index, resolve_devmap_bin, run_devmap

MIN_SIGNATURE_NODES = 32


class TopologyEClones:
    def __init__(self, devmap_bin: Optional[str] = None):
        self.devmap_bin = resolve_devmap_bin(devmap_bin)
        self.ground_truth_t1: Set[Tuple[str, str]] = set()
        self.ground_truth_t2: Set[Tuple[str, str]] = set()
        self.ground_truth_trivial: Set[str] = set()

    def _render_t1_func(self, idx: int) -> str:
        # > 60 parse nodes; unique name `exact_algo_{idx}` ensures each pair
        # forms its own distinct Exact group.
        return (
            f"def exact_algo_{idx}(items, threshold):\n"
            f"    total = {idx}\n"
            f"    for pos in range(len(items)):\n"
            f"        val = items[pos]\n"
            f"        if val > threshold:\n"
            f"            total = total + val * 2 + {idx + 1}\n"
            f"        else:\n"
            f"            total = total + val - {idx + 1}\n"
            f"    return total\n"
        )

    def _render_t2_pair(self, idx: int) -> Tuple[str, str]:
        # Give each pair `idx` a distinct AST shape (varying the number of
        # accumulator steps) so all 20 pairs form 20 distinct Structural groups
        # and never collide with each other or with Type-1 shapes.
        extra_orig = "\n".join(
            f"    acc = acc + step_a_{k} * {k + 2}" for k in range(idx + 1)
        )
        extra_clone = "\n".join(
            f"    out = out + factor_b_{k} * {k + 100}" for k in range(idx + 1)
        )
        orig_inits = "\n".join(f"    step_a_{k} = {k + 1}" for k in range(idx + 1))
        clone_inits = "\n".join(f"    factor_b_{k} = {k + 50}" for k in range(idx + 1))

        orig = (
            f"def t2_orig_{idx}(input_vec, limit):\n"
            f"    acc = 10\n"
            f"{orig_inits}\n"
            f"    for elem in input_vec:\n"
            f"        if elem > limit:\n"
            f"            acc = acc + elem * 3\n"
            f"        elif elem < 0:\n"
            f"            acc = acc - elem\n"
            f"{extra_orig}\n"
            f"    return acc\n"
        )
        clone = (
            f"def t2_clone_{idx}(raw_records, cutoff):\n"
            f"    out = 99\n"
            f"{clone_inits}\n"
            f"    for rec in raw_records:\n"
            f"        if rec > cutoff:\n"
            f"            out = out + rec * 7\n"
            f"        elif rec < 0:\n"
            f"            out = out - rec\n"
            f"{extra_clone}\n"
            f"    return out\n"
        )
        return orig, clone

    def _generate_repo(self, repo_dir: Path) -> None:
        self.ground_truth_t1.clear()
        self.ground_truth_t2.clear()
        self.ground_truth_trivial.clear()

        exact_a = repo_dir / "exact_a"
        exact_b = repo_dir / "exact_b"
        exact_a.mkdir(parents=True, exist_ok=True)
        exact_b.mkdir(parents=True, exist_ok=True)

        # 1. 20 Type-1 exact duplicate pairs across two files
        t1_a_lines: List[str] = []
        t1_b_lines: List[str] = ["# Exact clones with added comments\n"]
        for i in range(20):
            fn = self._render_t1_func(i)
            t1_a_lines.append(fn)
            t1_b_lines.append(f"# Copy of exact_algo_{i}\n" + fn)
            self.ground_truth_t1.add(
                (f"exact_a/dups.py::exact_algo_{i}", f"exact_b/dups.py::exact_algo_{i}")
            )
        (exact_a / "dups.py").write_text("\n".join(t1_a_lines), encoding="utf-8")
        (exact_b / "dups.py").write_text("\n".join(t1_b_lines), encoding="utf-8")

        # 2. 20 Type-2 structural duplicate pairs
        t2_lines: List[str] = []
        for i in range(20):
            orig, clone = self._render_t2_pair(i)
            t2_lines.append(orig)
            t2_lines.append(clone)
            self.ground_truth_t2.add(
                (f"structural.py::t2_orig_{i}", f"structural.py::t2_clone_{i}")
            )
        (repo_dir / "structural.py").write_text("\n".join(t2_lines), encoding="utf-8")

        # 3. 50 trivial getters/accessors (< MIN_SIGNATURE_NODES = 32)
        trivial_lines: List[str] = ["class TrivialHolder:"]
        for i in range(50):
            name = f"trivial_accessor_{i}"
            trivial_lines.append(f"    def {name}(self):")
            trivial_lines.append("        return self.x")
            self.ground_truth_trivial.add(name)
        (repo_dir / "trivial.py").write_text("\n".join(trivial_lines) + "\n", encoding="utf-8")

    def verify(self) -> Dict[str, Any]:
        with tempfile.TemporaryDirectory(prefix="devmap_topo_e_") as tmp:
            repo_dir = Path(tmp) / "repo"
            repo_dir.mkdir()
            db_path = Path(tmp) / "devmap.sqlite"

            self._generate_repo(repo_dir)
            assert len(self.ground_truth_t1) == 20
            assert len(self.ground_truth_t2) == 20
            assert len(self.ground_truth_trivial) == 50

            build_index(repo_dir, db_path, devmap_bin=self.devmap_bin)

            resp = run_devmap(
                [
                    "clones",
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
            groups_block = resp.get("groups")
            assert isinstance(groups_block, dict), f"Unexpected clones payload: {resp}"
            assert groups_block.get("truncated") is False, f"devmap clones output truncated: {resp}"
            groups = groups_block.get("items", [])

            exact_groups: List[Set[str]] = []
            structural_groups: List[Set[str]] = []
            all_reported_symbol_names: Set[str] = set()

            for group in groups:
                kind = group.get("kind")
                min_nodes = int(group.get("min_nodes", 0))
                assert min_nodes >= MIN_SIGNATURE_NODES, (
                    f"Clone group below MIN_SIGNATURE_NODES ({MIN_SIGNATURE_NODES}): {group}"
                )
                qnames = {str(m["qualified_name"]) for m in group.get("members", [])}
                for m in group.get("members", []):
                    sym = str(m.get("symbol_name", ""))
                    all_reported_symbol_names.add(sym)
                    all_reported_symbol_names.add(sym.rsplit(".", 1)[-1])
                if kind == "Exact":
                    exact_groups.append(qnames)
                elif kind == "Structural":
                    structural_groups.append(qnames)

            t1_hits = sum(
                1
                for a, b in self.ground_truth_t1
                if any(a in g and b in g for g in exact_groups)
            )
            t2_hits = sum(
                1
                for a, b in self.ground_truth_t2
                if any(a in g and b in g for g in structural_groups)
            )

            t1_recall = t1_hits / len(self.ground_truth_t1)
            t2_recall = t2_hits / len(self.ground_truth_t2)

            assert t1_recall == 1.0, (
                f"Expected 1.0 Type-1 Exact recall, got {t1_recall} ({t1_hits}/20)"
            )
            assert t2_recall == 1.0, (
                f"Expected 1.0 Type-2 Structural recall, got {t2_recall} ({t2_hits}/20)"
            )

            leaked_trivial = self.ground_truth_trivial & all_reported_symbol_names
            assert not leaked_trivial, (
                f"Trivial accessors (< {MIN_SIGNATURE_NODES} nodes) leaked into devmap clones: "
                f"{sorted(leaked_trivial)}"
            )
            suppressed_count = len(self.ground_truth_trivial - leaked_trivial)
            noise_floor = len(leaked_trivial) / len(self.ground_truth_trivial)

            return {
                "status": "PASS",
                "t1_clones_recall": t1_recall,
                "t2_clones_recall": t2_recall,
                "trivial_accessors_suppressed": suppressed_count,
                "trivial_noise_floor": noise_floor,
            }
