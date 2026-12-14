"""Topology-E: Clone Matrix (backed by the real Rust `devmap` engine).

Generates a synthetic multi-file corpus on disk, indexes it with `devmap build --full`,
and queries `devmap clones --json` to verify:
- 20 Type-1 exact duplicate function pairs (renamed functions, identical bodies): 100% recall.
- 20 Type-2 structural duplicate function pairs (renamed variables, identical AST shape): 100% recall.
- Type-3 near-clone function pairs (single-statement edit, shingle LSH): 100% recall.
- Declaration edits on Type-1 pairs (a decorator and a return-type annotation added
  to the clone, body unchanged): still matched as `exact`, 100% recall.
- Type-3 single-statement edits (one trailing call added to a >= 32-node body): matched
  as `near`, 100% recall.
- Renamed duplicate type declarations (Rust structs, Go structs, TypeScript interfaces):
  matched as `exact`, never `structural` or `near`; Go structs whose field names differ
  never form a `structural` group.
- Sub-function duplicated 40+-node loop across distinct functions: detected under
  `--granularity blocks`, while inner loops of duplicated whole functions are subsumed.
- 50 trivial getters/accessors (< MIN_SIGNATURE_NODES = 32): 0.0 noise floor.
"""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import tempfile
from pathlib import Path
from typing import Any, Dict, List, Set, Tuple

MIN_SIGNATURE_NODES = 32


def _find_or_build_devmap_bin() -> Path:
    env_bin = os.environ.get("DEVMAP_BIN")
    if env_bin and Path(env_bin).is_file():
        return Path(env_bin)

    repo_root = Path(__file__).resolve().parents[2]
    rust_dir = repo_root / "rust"
    for profile in ("debug", "release"):
        candidate = rust_dir / "target" / profile / "devmap"
        if candidate.is_file():
            return candidate

    which_bin = shutil.which("devmap")
    if which_bin:
        return Path(which_bin)

    subprocess.run(
        ["cargo", "build", "-p", "devmap-cli", "--bin", "devmap"],
        cwd=rust_dir,
        check=True,
        capture_output=True,
        text=True,
    )
    built = rust_dir / "target" / "debug" / "devmap"
    if not built.is_file():
        raise FileNotFoundError(f"Expected devmap binary at {built}")
    return built


def _pair_key(a: str, b: str) -> Tuple[str, str]:
    return (a, b) if a <= b else (b, a)


def _t1_decl_body(cluster_id: int) -> str:
    # Distinct body per cluster (different constants/operations) so clusters
    # never collide with each other while staying well above 32 AST nodes.
    return (
        f"    acc_{cluster_id} = {cluster_id * 7 + 3}\n"
        f"    for item in records:\n"
        f"        if item.active and item.weight > {cluster_id + 1}:\n"
        f"            acc_{cluster_id} += item.value * scale + {cluster_id * 11}\n"
        f"        else:\n"
        f"            acc_{cluster_id} -= item.penalty + {cluster_id}\n"
        f"    if acc_{cluster_id} < 0:\n"
        f"        acc_{cluster_id} = {cluster_id * 13}\n"
        f"    return acc_{cluster_id}\n"
    )


def _t3_edit_bodies(cluster_id: int) -> Tuple[str, str]:
    base = (
        f"    total = {cluster_id * 100 + 1}\n"
        f"    count = 0\n"
        f"    for row in rows:\n"
        f"        if row.active and row.amount > {cluster_id + 5}:\n"
        f"            total += row.amount * rate + {cluster_id * 3}\n"
        f"            count += 1\n"
        f"        else:\n"
        f"            total -= row.penalty\n"
        f"    if count > limit:\n"
        f"        total = total * 2 + {cluster_id}\n"
    )
    return (
        f"{base}    return total\n",
        f"{base}    audit_trace_{cluster_id}(total, count)\n    return total\n",
    )


class TopologyEClones:
    def __init__(self) -> None:
        self.ground_truth_t1: Set[Tuple[str, str]] = set()
        self.ground_truth_t2: Set[Tuple[str, str]] = set()
        self.ground_truth_t1_decl_edits: Set[Tuple[str, str]] = set()
        self.ground_truth_t3: Set[Tuple[str, str]] = set()
        self.ground_truth_t3_edits: Set[Tuple[str, str]] = set()
        self.ground_truth_types: Set[Tuple[str, str]] = set()
        self.ground_truth_trivial: Set[str] = set()
        self._build_ground_truth()

    def _build_ground_truth(self) -> None:
        for i in range(20):
            self.ground_truth_t1.add(_pair_key(f"t1_orig_{i}", f"t1_clone_{i}"))
            self.ground_truth_t2.add(_pair_key(f"t2_orig_{i}", f"t2_clone_{i}"))
        for i in range(4):
            self.ground_truth_t3.add(_pair_key(f"t3_orig_{i}", f"t3_clone_{i}"))
        for i in range(10):
            self.ground_truth_t1_decl_edits.add(_pair_key(f"t1d_orig_{i}", f"t1d_clone_{i}"))
        for i in range(5):
            self.ground_truth_t3_edits.add(_pair_key(f"t3e_orig_{i}", f"t3e_near_{i}"))
        self.ground_truth_types.add(_pair_key("InvoiceRecord", "ReceiptRecord"))
        self.ground_truth_types.add(_pair_key("RecordAlpha", "RecordBeta"))
        self.ground_truth_types.add(_pair_key("NodeAlpha", "NodeBeta"))
        self.ground_truth_types.add(_pair_key("SchemaAlpha", "SchemaBeta"))
        for i in range(50):
            self.ground_truth_trivial.add(f"trivial_accessor_{i}")

    def _write_corpus(self, root: Path) -> None:
        src = root / "src"
        src.mkdir(parents=True, exist_ok=True)

        # 1. 20 Type-1 exact clone pairs (distinct constant per pair so each pair is its own cluster).
        t1_a_lines: List[str] = []
        t1_b_lines: List[str] = []
        for i in range(20):
            body = (
                f"    acc = {i + 1}\n"
                f"    for row in rows:\n"
                f"        if row.active and row.code == {100 + i}:\n"
                f"            acc += row.amount * rate + {i + 3}\n"
                f"        elif row.pending:\n"
                f"            acc += row.amount - {i + 2}\n"
                f"        else:\n"
                f"            acc -= row.penalty * 2\n"
                f"    return acc\n\n"
            )
            t1_a_lines.append(f"def t1_orig_{i}(rows, rate):\n{body}")
            t1_b_lines.append(f"def t1_clone_{i}(rows, rate):\n{body}")
        (src / "t1_a.py").write_text("".join(t1_a_lines), encoding="utf-8")
        (src / "t1_b.py").write_text("".join(t1_b_lines), encoding="utf-8")

        # 2. 20 Type-2 structural clone pairs (renamed identifiers + distinct literals, identical AST).
        t2_a_lines: List[str] = []
        t2_b_lines: List[str] = []
        for i in range(20):
            # Vary the number of extra adjustment lines slightly by i % 4 and operator pattern
            # while keeping orig_i and clone_i structurally identical with renamed identifiers.
            extra_a = "".join(
                f"    total_a_{i} += bonus_{i} + {k + 1}\n" for k in range(i % 5)
            )
            extra_b = "".join(
                f"    sum_b_{i} += credit_{i} + {k + 99}\n" for k in range(i % 5)
            )
            t2_a_lines.append(
                f"def t2_orig_{i}(items_{i}, factor_{i}, bonus_{i}):\n"
                f"    total_a_{i} = {i + 10}\n"
                f"    for entry_{i} in items_{i}:\n"
                f"        if entry_{i}.enabled:\n"
                f"            total_a_{i} += entry_{i}.value * factor_{i}\n"
                f"        else:\n"
                f"            total_a_{i} -= entry_{i}.cost\n"
                f"{extra_a}"
                f"    return total_a_{i}\n\n"
            )
            t2_b_lines.append(
                f"def t2_clone_{i}(records_{i}, weight_{i}, credit_{i}):\n"
                f"    sum_b_{i} = {i + 500}\n"
                f"    for item_{i} in records_{i}:\n"
                f"        if item_{i}.valid:\n"
                f"            sum_b_{i} += item_{i}.score * weight_{i}\n"
                f"        else:\n"
                f"            sum_b_{i} -= item_{i}.fee\n"
                f"{extra_b}"
                f"    return sum_b_{i}\n\n"
            )
        (src / "t2_a.py").write_text("".join(t2_a_lines), encoding="utf-8")
        (src / "t2_b.py").write_text("".join(t2_b_lines), encoding="utf-8")

        # 3. Type-3 near-clone pairs (single extra guard statement in clone, high shingle Jaccard).
        t3_a_lines: List[str] = []
        t3_b_lines: List[str] = []
        for i in range(4):
            shared_body = (
                f"    total = {i + 1}\n"
                f"    discount = 0\n"
                f"    for row in rows:\n"
                f"        if row.active and row.tier > 2:\n"
                f"            total += row.amount * rate + row.bonus\n"
                f"            discount += row.rebate\n"
                f"        elif row.pending:\n"
                f"            total += row.amount - row.fee\n"
                f"        else:\n"
                f"            total -= row.penalty * 2\n"
                f"    for extra in extras:\n"
                f"        if extra.verified:\n"
                f"            total += extra.delta * rate\n"
                f"        else:\n"
                f"            discount += extra.offset\n"
                f"    if total > limit:\n"
                f"        total = limit - discount\n"
                f"    elif total < 0:\n"
                f"        total = 0\n"
                f"    return total - discount\n\n"
            )
            t3_a_lines.append(f"def t3_orig_{i}(rows, extras, rate, limit):\n{shared_body}")
            t3_b_lines.append(
                f"def t3_clone_{i}(rows, extras, rate, limit):\n"
                f"    if not rows:\n"
                f"        return 0\n"
                f"{shared_body}"
            )
        (src / "t3_a.py").write_text("".join(t3_a_lines), encoding="utf-8")
        (src / "t3_b.py").write_text("".join(t3_b_lines), encoding="utf-8")

        # 1b. Type-1 pairs whose clone adds a decorator and a return-type annotation
        # (declaration edits only; the body is identical).
        t1d_a_lines: List[str] = []
        t1d_b_lines: List[str] = []
        for i in range(10):
            body = _t1_decl_body(i)
            t1d_a_lines.append(f"def t1d_orig_{i}(records, scale):\n{body}\n")
            t1d_b_lines.append(
                f"@instrumented\ndef t1d_clone_{i}(records, scale) -> int:\n{body}\n"
            )
        (src / "t1d_a.py").write_text("".join(t1d_a_lines), encoding="utf-8")
        (src / "t1d_b.py").write_text("".join(t1d_b_lines), encoding="utf-8")

        # 3b. Type-3 single-statement edits (one trailing call added to a >= 32-node body).
        t3e_a_lines: List[str] = []
        t3e_b_lines: List[str] = []
        for i in range(5):
            base_body, edit_body = _t3_edit_bodies(i)
            t3e_a_lines.append(f"def t3e_orig_{i}(rows, rate, limit):\n{base_body}\n")
            t3e_b_lines.append(f"def t3e_near_{i}(rows, rate, limit):\n{edit_body}\n")
        (src / "t3e_a.py").write_text("".join(t3e_a_lines), encoding="utf-8")
        (src / "t3e_b.py").write_text("".join(t3e_b_lines), encoding="utf-8")

        # 4. Renamed duplicate Rust struct types (exact match, must NOT be structural or near).
        struct_fields = (
            "    pub id: u64,\n"
            "    pub account_id: String,\n"
            "    pub subtotal_cents: i64,\n"
            "    pub tax_cents: i64,\n"
            "    pub total_cents: i64,\n"
            "    pub currency: String,\n"
            "    pub issued_at: u64,\n"
            "    pub paid: bool,\n"
        )
        (src / "types_a.rs").write_text(
            f"pub struct InvoiceRecord {{\n{struct_fields}}}\n", encoding="utf-8"
        )
        (src / "types_b.rs").write_text(
            f"pub struct ReceiptRecord {{\n{struct_fields}}}\n", encoding="utf-8"
        )

        # 4b. Renamed duplicate types in Go, Rust and TypeScript (exact match), plus Go
        # structs with different field names that must NOT be grouped structurally.
        go_fields = (
            "\tPath string\n\tLine int\n\tText string\n\tScore float64\n"
            "\tKind string\n\tOwner string\n\tDepth int\n\tRatio float64\n"
            "\tLabel string\n\tCount int\n\tFlags int\n\tNote string\n"
        )
        go_diff_fields = (
            "\tFile string\n\tRow int\n\tBody string\n\tWeight float64\n"
            "\tTag string\n\tAuthor string\n\tLevel int\n\tFactor float64\n"
            "\tTitle string\n\tTotal int\n\tBits int\n\tMemo string\n"
        )
        (src / "types_a.go").write_text(
            f"package models\n\ntype RecordAlpha struct {{\n{go_fields}}}\n\n"
            f"type DistinctOne struct {{\n{go_fields}}}\n",
            encoding="utf-8",
        )
        (src / "types_b.go").write_text(
            f"package models\n\ntype RecordBeta struct {{\n{go_fields}}}\n\n"
            f"type DistinctTwo struct {{\n{go_diff_fields}}}\n",
            encoding="utf-8",
        )
        node_fields = (
            "    pub path: String,\n    pub line: usize,\n    pub text: String,\n"
            "    pub score: f64,\n    pub kind: String,\n    pub owner: String,\n"
            "    pub depth: usize,\n    pub ratio: f64,\n"
        )
        (src / "nodes_a.rs").write_text(
            f"pub struct NodeAlpha {{\n{node_fields}}}\n", encoding="utf-8"
        )
        (src / "nodes_b.rs").write_text(f"struct NodeBeta {{\n{node_fields}}}\n", encoding="utf-8")
        ts_fields = (
            "  id: string;\n  name: string;\n  score: number;\n  active: boolean;\n"
            "  owner: string;\n  depth: number;\n  ratio: number;\n  label: string;\n"
            "  count: number;\n"
        )
        (src / "types_a.ts").write_text(
            f"export interface SchemaAlpha {{\n{ts_fields}}}\n", encoding="utf-8"
        )
        (src / "types_b.ts").write_text(f"interface SchemaBeta {{\n{ts_fields}}}\n", encoding="utf-8")

        # 5. Sub-function block clone across distinct functions + whole-function duplicate subsumption.
        shared_loop = (
            "    for entry in records:\n"
            "        if entry.active and entry.weight > 0:\n"
            "            score += entry.value * entry.weight + entry.bonus\n"
            "        elif entry.pending:\n"
            "            score += entry.value - entry.discount\n"
            "        else:\n"
            "            score -= entry.penalty * 2\n"
        )
        (src / "blocks_a.py").write_text(
            "def pipeline_alpha(records, header, config):\n"
            "    score = len(header) * 10\n"
            "    if config.strict:\n"
            "        for h in header:\n"
            "            if h.startswith('X-'):\n"
            "                score += len(h) * 3\n"
            "            elif h.startswith('Y-'):\n"
            "                score -= len(h)\n"
            "    cache = {}\n"
            "    for idx, name in enumerate(config.tags):\n"
            "        cache[name] = idx * score + 7\n"
            f"{shared_loop}"
            "    summary = {'total': score, 'keys': len(cache)}\n"
            "    return summary['total'] + summary['keys']\n",
            encoding="utf-8",
        )
        (src / "blocks_b.py").write_text(
            "def pipeline_beta(records, footer, seed, mode):\n"
            "    score = seed - len(footer)\n"
            "    while score < 0 and mode > 0:\n"
            "        score += mode * 5\n"
            "        mode -= 1\n"
            "    try:\n"
            "        ratio = footer[0] / (seed + 1)\n"
            "    except ZeroDivisionError:\n"
            "        ratio = 0\n"
            "    score += int(ratio * 100)\n"
            f"{shared_loop}"
            "    output = [score, seed, mode]\n"
            "    return sum(output) * 3\n",
            encoding="utf-8",
        )
        (src / "whole_a.py").write_text(
            "def whole_dup_a(records):\n"
            "    score = 0\n"
            f"{shared_loop}"
            "    return score\n",
            encoding="utf-8",
        )
        (src / "whole_b.py").write_text(
            "def whole_dup_b(records):\n"
            "    score = 0\n"
            f"{shared_loop}"
            "    return score\n",
            encoding="utf-8",
        )

        # 6. 50 trivial getters/accessors (< MIN_SIGNATURE_NODES = 32).
        trivial_lines = [
            f"def trivial_accessor_{i}(obj):\n    return obj.field_x\n\n"
            for i in range(50)
        ]
        (src / "trivial.py").write_text("".join(trivial_lines), encoding="utf-8")

    def _run_devmap_clones(
        self, devmap_bin: Path, db_path: Path, granularity: str
    ) -> Dict[str, Any]:
        proc = subprocess.run(
            [
                str(devmap_bin),
                "clones",
                "--db",
                str(db_path),
                "--json",
                "--progress",
                "never",
                "--no-freshness-walk",
                "--budget",
                "100000",
                "--granularity",
                granularity,
            ],
            check=True,
            capture_output=True,
            text=True,
        )
        return json.loads(proc.stdout)

    def verify(self) -> Dict[str, Any]:
        devmap_bin = _find_or_build_devmap_bin()
        with tempfile.TemporaryDirectory(prefix="devmap_topology_e_") as tmp:
            root = Path(tmp)
            self._write_corpus(root)
            db_path = root / ".devmap" / "devmap.sqlite"
            db_path.parent.mkdir(parents=True, exist_ok=True)

            subprocess.run(
                [
                    str(devmap_bin),
                    "build",
                    "--full",
                    "--db",
                    str(db_path),
                    "--progress",
                    "never",
                    str(root),
                ],
                check=True,
                capture_output=True,
                text=True,
            )

            symbol_report = self._run_devmap_clones(devmap_bin, db_path, "symbols")
            block_report = self._run_devmap_clones(devmap_bin, db_path, "blocks")

        symbol_groups = symbol_report["groups"]["items"]
        block_groups = block_report["groups"]["items"]

        def pairs_in_groups(groups: List[Dict[str, Any]], kind: str) -> Set[Tuple[str, str]]:
            found: Set[Tuple[str, str]] = set()
            for g in groups:
                if g["kind"].lower() != kind.lower():
                    continue
                names = [m["symbol_name"] for m in g["members"]]
                for idx in range(len(names)):
                    for jdx in range(idx + 1, len(names)):
                        found.add(_pair_key(names[idx], names[jdx]))
            return found

        exact_pairs = pairs_in_groups(symbol_groups, "exact")
        structural_pairs = pairs_in_groups(symbol_groups, "structural")
        near_pairs = pairs_in_groups(symbol_groups, "near")

        # 1. 100% recall on Type-1 exact function clones.
        t1_recall = len(exact_pairs & self.ground_truth_t1) / len(self.ground_truth_t1)
        assert t1_recall == 1.0, (
            f"Expected 1.0 T1 recall, got {t1_recall}; missing={self.ground_truth_t1 - exact_pairs}"
        )

        # 1b. Declaration edits (decorator, return-type annotation) keep a Type-1 pair exact.
        decl_edit_recall = len(exact_pairs & self.ground_truth_t1_decl_edits) / len(
            self.ground_truth_t1_decl_edits
        )
        assert decl_edit_recall == 1.0, (
            f"Expected 1.0 declaration-edit T1 recall, got {decl_edit_recall}; "
            f"missing={self.ground_truth_t1_decl_edits - exact_pairs}"
        )

        # 2. 100% recall on Type-2 structural function clones.
        t2_recall = len(structural_pairs & self.ground_truth_t2) / len(self.ground_truth_t2)
        assert t2_recall == 1.0, (
            f"Expected 1.0 T2 recall, got {t2_recall}; missing={self.ground_truth_t2 - structural_pairs}"
        )

        # 3. 100% recall on Type-3 near-clone functions.
        t3_recall = len(near_pairs & self.ground_truth_t3) / len(self.ground_truth_t3)
        assert t3_recall == 1.0, (
            f"Expected 1.0 T3 near-clone recall, got {t3_recall}; "
            f"missing={self.ground_truth_t3 - near_pairs}"
        )

        # 3b. 100% recall on Type-3 single-statement edits.
        t3_edit_recall = len(near_pairs & self.ground_truth_t3_edits) / len(
            self.ground_truth_t3_edits
        )
        assert t3_edit_recall == 1.0, (
            f"Expected 1.0 T3 single-statement-edit recall, got {t3_edit_recall}; "
            f"missing={self.ground_truth_t3_edits - near_pairs}"
        )

        # 4. Renamed duplicate Rust struct types match exact and NEVER structural or near.
        types_recall = len(exact_pairs & self.ground_truth_types) / len(self.ground_truth_types)
        assert types_recall == 1.0, (
            f"Expected renamed types to match exact, got {types_recall}; "
            f"missing={self.ground_truth_types - exact_pairs}"
        )
        assert not (structural_pairs & self.ground_truth_types), (
            "Type declarations must never produce structural clone groups"
        )
        assert not (near_pairs & self.ground_truth_types), (
            "Type declarations must never produce near clone groups"
        )
        assert _pair_key("DistinctOne", "DistinctTwo") not in structural_pairs, (
            "Structs with different field names must not form a structural group"
        )

        # 5. Sub-function block clones detected across pipeline_alpha/pipeline_beta,
        # while inner blocks of whole_dup_a/whole_dup_b are subsumed.
        assert block_groups, "Expected sub-function block clone groups under --granularity blocks"
        assert all(g.get("is_block", False) for g in block_groups)
        found_alpha_beta_block = any(
            any(m["symbol_name"] == "pipeline_alpha" for m in g["members"])
            and any(m["symbol_name"] == "pipeline_beta" for m in g["members"])
            for g in block_groups
        )
        assert found_alpha_beta_block, (
            f"Expected duplicated loop block between pipeline_alpha and pipeline_beta: {block_groups}"
        )
        leaked_whole_block = any(
            all(m["symbol_name"] in {"whole_dup_a", "whole_dup_b"} for m in g["members"])
            for g in block_groups
        )
        assert not leaked_whole_block, (
            f"Inner blocks of whole_dup_a/whole_dup_b must be subsumed: {block_groups}"
        )

        # 6. 0% trivial noise floor: none of the 50 trivial accessors leak into any group.
        all_reported_names = {
            m["symbol_name"]
            for g in (symbol_groups + block_groups)
            for m in g["members"]
        }
        leaked_trivial = all_reported_names & self.ground_truth_trivial
        assert not leaked_trivial, f"Trivial accessors leaked into clone groups: {leaked_trivial}"

        return {
            "status": "PASS",
            "engine": "devmap-rust",
            "t1_clones_recall": t1_recall,
            "declaration_edits_recall": decl_edit_recall,
            "t2_clones_recall": t2_recall,
            "t3_clones_recall": t3_recall,
            "t3_near_clones_recall": t3_edit_recall,
            "renamed_types_recall": types_recall,
            "block_clones_recall": 1.0,
            "whole_function_blocks_subsumed": True,
            "trivial_accessors_suppressed": len(self.ground_truth_trivial),
            "trivial_noise_floor": 0.0,
        }


if __name__ == "__main__":
    print(json.dumps(TopologyEClones().verify(), indent=2))
