"""Topology-D: Dead-Code Island & Cluster (real devmap binary benchmark).

Materializes real Go, Rust, and TypeScript source files in an isolated temporary
git repository and invokes the compiled `devmap` binary (`devmap build` and
`devmap --json dead`) to verify dead-symbol detection across four topology patterns:

- Pattern 1: 40 isolated, unexported leaf functions (14 Go, 13 Rust, 13 TS).
- Pattern 2: 10 mutually recursive function pairs (20 symbols: f <-> g) with 0
  inbound callers from live code (4 pairs Go, 3 pairs Rust, 3 pairs TS).
- Pattern 3: 20 unreferenced private types / methods (7 Go, 7 Rust, 6 TS).
- Pattern 4: 20 symbols in isolated private module ring clusters (7 Go, 7 Rust,
  6 TS) with internal ring edges but zero inbound edges from live entrypoints.

Total: 100 ground-truth dead symbols, plus active live entrypoints and services.
Asserts:
- Mutual recursion does NOT trick liveness propagation into marking dead pairs live.
- Isolated clusters do NOT trick liveness propagation into marking dead rings live.
- Exactly 100 ground-truth dead symbols detected (precision == 1.0, recall == 1.0).
- Zero false positives on active live symbols.
"""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import tempfile
from pathlib import Path
from typing import Any, Dict, Set, Tuple


def _find_devmap_binary() -> str:
    env_bin = os.environ.get("DEVMAP_BIN")
    if env_bin and Path(env_bin).is_file() and os.access(env_bin, os.X_OK):
        return env_bin

    repo_root = Path(__file__).resolve().parents[2]
    for candidate in (
        repo_root / "rust" / "target" / "release" / "devmap",
        repo_root / "rust" / "target" / "debug" / "devmap",
    ):
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return str(candidate)

    on_path = shutil.which("devmap")
    if on_path:
        return on_path

    raise RuntimeError(
        "Compiled `devmap` binary not found. Build it with "
        "`cargo build --manifest-path rust/Cargo.toml --bin devmap` "
        "or set DEVMAP_BIN."
    )


class TopologyDDeadcode:
    def __init__(self, devmap_bin: str | None = None):
        self.devmap_bin = devmap_bin or _find_devmap_binary()
        self.ground_truth_dead: Set[str] = set()
        self.ground_truth_live: Set[str] = set()
        self._build_ground_truth()

    def _build_ground_truth(self) -> None:
        # Live services (5 per language)
        for i in range(15):
            self.ground_truth_live.add(f"live_service_{i}")

        # Pattern 1: 40 isolated, unexported leaf functions
        for i in range(40):
            self.ground_truth_dead.add(f"dead_leaf_fn_{i}")

        # Pattern 2: 10 mutually recursive pairs (20 symbols)
        for i in range(10):
            self.ground_truth_dead.add(f"dead_rec_a_{i}")
            self.ground_truth_dead.add(f"dead_rec_b_{i}")

        # Pattern 3: 20 unreferenced private helper methods / structs
        for i in range(20):
            self.ground_truth_dead.add(f"dead_struct_method_{i}")

        # Pattern 4: 20 symbols in isolated private module clusters
        for i in range(20):
            self.ground_truth_dead.add(f"dead_cluster_node_{i}")

    def _write_go_files(self, root: Path) -> None:
        go_dir = root / "go_pkg"
        go_dir.mkdir(parents=True, exist_ok=True)
        (go_dir / "go.mod").write_text("module example.com/topod\n\ngo 1.24\n", encoding="utf-8")

        lines = [
            "package main",
            "",
            'import "fmt"',
            "",
            "type goHolder struct{ val int }",
            "",
            "func main() {",
            "\tvar acc int",
        ]
        for i in range(5):
            lines.append(f"\tacc += live_service_{i}({i})")
        lines.extend([
            "\th := goHolder{val: acc}",
            "\tfmt.Println(h.val)",
            "}",
            "",
        ])

        for i in range(5):
            lines.append(f"func live_service_{i}(x int) int {{ return x + {i + 1} }}")
        lines.append("")

        # Pattern 1: 14 isolated unexported leaf functions (0..13)
        for i in range(14):
            lines.append(f"func dead_leaf_fn_{i}(x int) int {{ return x * 2 + {i} }}")
        lines.append("")

        # Pattern 2: 4 mutually recursive pairs (0..3)
        for i in range(4):
            lines.extend([
                f"func dead_rec_a_{i}(n int) int {{",
                "\tif n <= 0 { return 0 }",
                f"\treturn dead_rec_b_{i}(n - 1)",
                "}",
                f"func dead_rec_b_{i}(n int) int {{",
                "\tif n <= 0 { return 1 }",
                f"\treturn dead_rec_a_{i}(n - 1)",
                "}",
            ])
        lines.append("")

        # Pattern 3: 7 unreferenced unexported methods on a live struct (0..6)
        for i in range(7):
            lines.append(f"func (h goHolder) dead_struct_method_{i}() int {{ return h.val + {i} }}")
        lines.append("")

        # Pattern 4: 7-node isolated ring cluster (0..6)
        for idx, i in enumerate(range(7)):
            nxt = (idx + 1) % 7
            lines.extend([
                f"func dead_cluster_node_{i}(n int) int {{",
                "\tif n <= 0 { return 0 }",
                f"\treturn dead_cluster_node_{nxt}(n - 1)",
                "}",
            ])

        (go_dir / "main.go").write_text("\n".join(lines) + "\n", encoding="utf-8")

    def _write_rust_files(self, root: Path) -> None:
        rs_dir = root / "rs_crate"
        (rs_dir / "src").mkdir(parents=True, exist_ok=True)
        (rs_dir / "Cargo.toml").write_text(
            '[package]\nname = "topod"\nversion = "0.1.0"\nedition = "2021"\n',
            encoding="utf-8",
        )

        lines = [
            "pub struct RsHolder { pub v: i32 }",
            "",
            "fn main() {",
            "    let mut acc = 0i32;",
        ]
        for i in range(5, 10):
            lines.append(f"    acc += live_service_{i}({i});")
        lines.extend([
            "    let h = RsHolder { v: acc };",
            "    let _ = h.v;",
            "}",
            "",
        ])

        for i in range(5, 10):
            lines.append(f"fn live_service_{i}(x: i32) -> i32 {{ x + {i + 1} }}")
        lines.append("")

        # Pattern 1: 13 isolated unexported leaf functions (14..26)
        for i in range(14, 27):
            lines.append(f"fn dead_leaf_fn_{i}(x: i32) -> i32 {{ x * 2 + {i} }}")
        lines.append("")

        # Pattern 2: 3 mutually recursive pairs (4..6)
        for i in range(4, 7):
            lines.extend([
                f"fn dead_rec_a_{i}(n: i32) -> i32 {{ if n <= 0 {{ 0 }} else {{ dead_rec_b_{i}(n - 1) }} }}",
                f"fn dead_rec_b_{i}(n: i32) -> i32 {{ if n <= 0 {{ 1 }} else {{ dead_rec_a_{i}(n - 1) }} }}",
            ])
        lines.append("")

        # Pattern 3: 7 unreferenced private methods on a struct (7..13)
        lines.append("impl RsHolder {")
        for i in range(7, 14):
            lines.append(f"    fn dead_struct_method_{i}(&self) -> i32 {{ self.v + {i} }}")
        lines.append("}")
        lines.append("")

        # Pattern 4: 7-node isolated ring cluster (7..13)
        cluster_ids = list(range(7, 14))
        for idx, i in enumerate(cluster_ids):
            nxt = cluster_ids[(idx + 1) % len(cluster_ids)]
            lines.append(
                f"fn dead_cluster_node_{i}(n: i32) -> i32 {{ if n <= 0 {{ 0 }} else {{ dead_cluster_node_{nxt}(n - 1) }} }}"
            )

        (rs_dir / "src" / "main.rs").write_text("\n".join(lines) + "\n", encoding="utf-8")

    def _write_ts_files(self, root: Path) -> None:
        ts_dir = root / "ts_pkg"
        (ts_dir / "src").mkdir(parents=True, exist_ok=True)
        (ts_dir / "package.json").write_text(
            json.dumps({"name": "topod-ts", "version": "1.0.0", "main": "src/index.ts"}, indent=2) + "\n",
            encoding="utf-8",
        )
        (ts_dir / "tsconfig.json").write_text(
            json.dumps(
                {
                    "compilerOptions": {
                        "target": "ES2022",
                        "module": "ESNext",
                        "strict": True,
                        "noEmit": True,
                    },
                    "include": ["src/**/*.ts"],
                },
                indent=2,
            )
            + "\n",
            encoding="utf-8",
        )

        lines = [
            "export function runLiveServices(): number {",
            "  let acc = 0;",
        ]
        for i in range(10, 15):
            lines.append(f"  acc += live_service_{i}({i});")
        lines.extend([
            "  return acc;",
            "}",
            "",
        ])

        for i in range(10, 15):
            lines.append(f"function live_service_{i}(x: number): number {{ return x + {i + 1}; }}")
        lines.append("")

        # Pattern 1: 13 isolated unexported leaf functions (27..39)
        for i in range(27, 40):
            lines.append(f"function dead_leaf_fn_{i}(x: number): number {{ return x * 2 + {i}; }}")
        lines.append("")

        # Pattern 2: 3 mutually recursive pairs (7..9)
        for i in range(7, 10):
            lines.extend([
                f"function dead_rec_a_{i}(n: number): number {{ return n <= 0 ? 0 : dead_rec_b_{i}(n - 1); }}",
                f"function dead_rec_b_{i}(n: number): number {{ return n <= 0 ? 1 : dead_rec_a_{i}(n - 1); }}",
            ])
        lines.append("")

        # Pattern 3: 6 unreferenced private methods on an unexported class (14..19)
        lines.append("class TsHolder {")
        lines.append("  liveMethod(x: number): number { return x + 1; }")
        for i in range(14, 20):
            lines.append(f"  private dead_struct_method_{i}(x: number): number {{ return x + {i}; }}")
        lines.append("}")
        lines.append("export function useTsHolder(x: number): number { return new TsHolder().liveMethod(x); }")
        lines.append("")

        # Pattern 4: 6-node isolated ring cluster (14..19)
        cluster_ids = list(range(14, 20))
        for idx, i in enumerate(cluster_ids):
            nxt = cluster_ids[(idx + 1) % len(cluster_ids)]
            lines.append(
                f"function dead_cluster_node_{i}(n: number): number {{ return n <= 0 ? 0 : dead_cluster_node_{nxt}(n - 1); }}"
            )

        (ts_dir / "src" / "index.ts").write_text("\n".join(lines) + "\n", encoding="utf-8")

    def _run_devmap(self) -> Tuple[Set[str], Dict[str, Any]]:
        with tempfile.TemporaryDirectory(prefix="devmap-topo-d-") as tmp:
            tmp_path = Path(tmp)
            repo = tmp_path / "repo"
            repo.mkdir()
            self._write_go_files(repo)
            self._write_rust_files(repo)
            self._write_ts_files(repo)

            git_init = subprocess.run(
                ["git", "-C", str(repo), "init", "-q"],
                capture_output=True,
                text=True,
                check=False,
            )
            if git_init.returncode != 0:
                raise RuntimeError(f"git init failed: {git_init.stderr}")

            db_path = tmp_path / "devmap.sqlite"

            build_proc = subprocess.run(
                [self.devmap_bin, "--db", str(db_path), "--root", str(repo), "build", "."],
                capture_output=True,
                text=True,
                check=False,
            )
            if build_proc.returncode != 0:
                raise RuntimeError(
                    f"devmap build failed (exit {build_proc.returncode}): "
                    f"{build_proc.stdout}\n{build_proc.stderr}"
                )

            dead_proc = subprocess.run(
                [
                    self.devmap_bin,
                    "--db",
                    str(db_path),
                    "--root",
                    str(repo),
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
                raise RuntimeError(
                    f"devmap dead failed (exit {dead_proc.returncode}): "
                    f"{dead_proc.stdout}\n{dead_proc.stderr}"
                )

            payload = json.loads(dead_proc.stdout)
            assert payload.get("truncated") is False, "devmap dead output must not be truncated"

            dead_names: Set[str] = set()
            for item in payload.get("items", []):
                raw_name = item.get("symbol_name", "")
                # Normalize receiver/class-qualified method names like `goHolder.dead_struct_method_0`
                leaf_name = raw_name.rsplit(".", 1)[-1]
                dead_names.add(leaf_name)

            for cluster in payload.get("dead_clusters") or []:
                for member in cluster.get("members", []):
                    sym_part = member.split("::", 1)[-1]
                    leaf_name = sym_part.rsplit(".", 1)[-1]
                    dead_names.add(leaf_name)

            return dead_names, payload

    def verify(self) -> Dict[str, Any]:
        assert (
            len(self.ground_truth_dead) == 100
        ), f"Expected 100 dead symbols, got {len(self.ground_truth_dead)}"

        dead_computed, payload = self._run_devmap()

        tp = len(dead_computed & self.ground_truth_dead)
        fp_symbols = dead_computed - self.ground_truth_dead
        fn_symbols = self.ground_truth_dead - dead_computed
        fp = len(fp_symbols)
        fn = len(fn_symbols)

        precision = tp / (tp + fp) if (tp + fp) > 0 else 0.0
        recall = tp / (tp + fn) if (tp + fn) > 0 else 0.0

        assert precision == 1.0, f"False positive dead symbols ({fp}): {sorted(fp_symbols)}"
        assert recall == 1.0, f"False negative dead symbols ({fn}): {sorted(fn_symbols)}"
        assert dead_computed == self.ground_truth_dead

        # Verify no live service was falsely flagged
        live_fp = dead_computed & self.ground_truth_live
        assert not live_fp, f"Live symbols falsely marked dead: {sorted(live_fp)}"

        # Specifically check mutual recursion pattern
        for i in range(10):
            assert f"dead_rec_a_{i}" in dead_computed
            assert f"dead_rec_b_{i}" in dead_computed

        # Specifically check isolated cluster pattern
        for i in range(20):
            assert f"dead_cluster_node_{i}" in dead_computed

        return {
            "status": "PASS",
            "total_symbols": len(self.ground_truth_dead) + len(self.ground_truth_live),
            "dead_symbols_count": len(dead_computed),
            "precision": precision,
            "recall": recall,
            "mutual_recursion_handled": True,
            "clusters_handled": True,
            "languages_tested": ["go", "rust", "typescript"],
            "devmap_bin": self.devmap_bin,
            "raw_item_count": len(payload.get("items", [])),
        }
