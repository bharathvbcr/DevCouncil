from __future__ import annotations

import json
import os
import stat
import subprocess
import sys
import tempfile
import unittest
from unittest import mock
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import peer_stages as ps  # noqa: E402

FAKE_TOOL = """#!/usr/bin/env python3
import json, os, pathlib, re, sys
if sys.argv[1] == "--version":
    print("fake 1")
    sys.exit(0)
cmd, root, state = sys.argv[1:4]
store = pathlib.Path(state, "store.json")
if cmd == "index":
    if STALE and store.exists():
        sys.exit(0)
    rows = [[p.name, n] for p in pathlib.Path(root).glob("*.py") for n in re.findall(r"def (\\w+)", p.read_text())]
    if KEEP and store.exists():
        rows += [r for r in json.loads(store.read_text()) if r not in rows]
    store.write_text(json.dumps(rows))
else:
    rows = [{"file": f, "symbol": n} for f, n in json.loads(store.read_text()) if n == sys.argv[4]]
    print(json.dumps(rows))
"""


def _run(
    tmp: Path,
    stale: bool,
    never_forgets: bool = False,
    *,
    extra_args: list[str] | None = None,
    tool_version: str = "1",
    tool_key: str = "faketool",
) -> Path:
    repo = tmp / "src"
    repo.mkdir()
    (repo / "a.py").write_text("def alpha():\n    return 1\n")
    env = {**os.environ, "GIT_AUTHOR_NAME": "t", "GIT_AUTHOR_EMAIL": "t@example.com",
           "GIT_COMMITTER_NAME": "t", "GIT_COMMITTER_EMAIL": "t@example.com"}
    for argv in (["init", "-q"], ["add", "."], ["-c", "commit.gpgsign=false", "commit", "-qm", "x"]):
        subprocess.run(["git", *argv], cwd=repo, env=env, check=True)
    head = subprocess.run(["git", "rev-parse", "HEAD"], cwd=repo, capture_output=True, text=True).stdout.strip()
    tool = tmp / "faketool"
    tool.write_text(FAKE_TOOL.replace("STALE and", f"{stale} and").replace("KEEP and", f"{never_forgets} and"))
    tool.chmod(tool.stat().st_mode | stat.S_IEXEC)
    index = ["{binary}", "index", "{root}", "{state}"]
    config = {
        "title": "t", "notes": ["n"],
        "tools": {tool_key: {"binary": str(tool), "label": "Fake", "version": tool_version, "interface": "CLI"}},
        "custom_peers": {tool_key: {"binary": str(tool), "build": index, "build_cold": index,
                                    "search": ["{binary}", "search", "{root}", "{state}", "{query}"]}},
        "repositories": [{"name": "r", "path": str(repo), "revision": head, "language": "python", "files": 1,
                          "probe_file": "a.py", "query_file": "a.py", "query_symbol": "alpha"}],
    }
    path = tmp / "config.json"
    path.write_text(json.dumps(config))
    out = tmp / "out"
    ps.main(["--config", str(path), "--out", str(out), "--reps", "2", "--run-id", "t", "--max-busy", "1.0",
             *(extra_args or [])])
    return out


class PeerStagesTests(unittest.TestCase):
    def test_full_cycle_reports_min_and_spread(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out = _run(Path(tmp), stale=False)
            summary = json.loads((out / "summary.json").read_text())
            cells = {m["stage"]: m for m in summary["metrics"]}
            self.assertEqual(set(cells), {"cold", "refresh", "edit", "query_search"})
            self.assertTrue(all(m["n"] == 2 and 0 < m["min"] <= m["median"] <= m["max"] for m in cells.values()))
            self.assertFalse(list(out.glob("r-faketool-*")), "clones are removed after each cycle")

    def test_an_edit_the_index_never_saw_is_not_a_timing(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out = _run(Path(tmp), stale=True)
            stages = {m["stage"] for m in json.loads((out / "summary.json").read_text())["metrics"]}
            self.assertNotIn("edit", stages)
            self.assertIn("query_search", stages)
            self.assertIn("edit", (out / "REPORT.md").read_text().split("## Unverified cells")[1])

    def _cycle(self, tool: str = "devmap") -> ps.Cycle:
        adapter = mock.Mock(tool=tool)
        adapter.has_custom_callers_pipeline.return_value = False
        adapter.root = Path("/nonexistent")
        recorder = mock.Mock()
        recorder.command.return_value = {"ok": True, "wall_ms": 5.0, "exit_code": 0, "stderr": ""}
        repo = {"name": "r", "language": "python", "probe_file": "a.py", "query_symbol": "leaf",
                "query_file": "a.py", "query_callers": [["a.py", "use"]]}
        return ps.Cycle(recorder, adapter, {}, repo, {"rep": 0}, 1.0)

    def test_a_caller_answer_without_a_true_caller_is_not_a_timing(self) -> None:
        cycle = self._cycle()
        for source, expected in (("a.py::use", True), ("a.py::other", False)):
            cycle.adapter.custom_spec = None
            cycle.recorder.read_output.return_value = {"resolution": "Available", "truncated": False, "items": [
                {"edge_kind": "Calls", "target_symbol": "a.py::leaf", "source_symbol": source, "source_file": "a.py"}]}
            cycle.callers()
            self.assertEqual(cycle.samples[-1]["verified"], expected)

    def test_a_daemons_first_caller_query_is_kept_apart(self) -> None:
        # Gortex starts a language server on its first caller query, once per daemon.
        def ask(cycle: ps.Cycle) -> tuple[list[str], dict]:
            cycle.adapter.custom_spec = None
            cycle.adapter.callers.side_effect = lambda symbol: ["callers", symbol]
            cycle.recorder.command.side_effect = [{"ok": True, "wall_ms": wall, "exit_code": 0, "stderr": ""} for wall in (7000.0, 90.0)]
            cycle.recorder.read_output.return_value = {}
            with mock.patch.object(ps, "callers_projection", return_value=({("a.py", "use")}, False, None)):
                cycle.callers()
            return [call.args[1][1] for call in cycle.recorder.command.call_args_list], cycle.samples[-1]

        cycle = self._cycle("gortex")
        cycle.repo["warmup_symbol"] = "other"
        asked, row = ask(cycle)
        self.assertEqual((asked, row["wall_ms"], row["first_query_ms"]), (["other", "leaf"], 90.0, 7000.0))
        # A tool that starts a new process per command has nothing to warm up.
        cycle = self._cycle("codegraph")
        cycle.repo["warmup_symbol"] = "other"
        asked, row = ask(cycle)
        self.assertEqual((asked, row["wall_ms"], "first_query_ms" in row), (["leaf"], 7000.0, False))

    def test_an_edit_check_that_crashes_is_not_a_timing(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            cycle = self._cycle()
            cycle.adapter.root = Path(directory)
            (cycle.adapter.root / "a.py").write_text("x = 1\n")
            cycle.lookup = mock.Mock(side_effect=AttributeError("'list' object has no attribute 'get'"))
            cycle.edit()
            edits = [row for row in cycle.samples if row["stage"] == "edit"]
            self.assertEqual([(row["verified"], row["stale_after_restore"]) for row in edits], [(False, False)])

    def test_a_symbol_kept_after_the_revert_is_reported(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out = _run(Path(tmp), stale=False, never_forgets=True)
            summary = json.loads((out / "summary.json").read_text())
            self.assertIn("edit", {m["stage"] for m in summary["metrics"]})
            self.assertIn("Fake on r", summary["notes"][-1])

    def test_a_cell_missing_one_repetition_is_unverified(self) -> None:
        rows = [{"repo": "r", "tool": "t", "stage": "query_search", "rep": i, "wall_ms": 5.0, "verified": i != 1}
                for i in range(3)]
        metrics, unverified = ps.summarize(rows, 3)
        self.assertEqual(metrics, [])
        self.assertEqual(unverified[0]["verified_reps"], 2)

    def test_orders_change_every_tools_position(self) -> None:
        tools = ["a", "b", "c", "d", "e", "f"]
        orders = ps.rotated_orders(tools, 3)
        for tool in tools:
            self.assertGreater(len({order.index(tool) for order in orders}), 1, tool)

    def test_rss_counts_a_detached_process(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            child = subprocess.Popen([sys.executable, "-c", "import time; b = bytearray(40 << 20); time.sleep(30)"],
                                     env={**os.environ, "STATE": f"{tmp}/x"}, start_new_session=True)
            try:
                with ps.TreeRss(Path(tmp)) as rss:
                    ps.time.sleep(1.0)
                rss.reap()
                self.assertEqual(child.wait(timeout=5), -9)
            finally:
                child.kill()
                child.wait()
            self.assertGreater(rss.peak_kib, 40 * 1024)

    def test_extract_devmap_store_schema(self) -> None:
        self.assertEqual(
            ps.extract_devmap_store_schema(
                "devmap 0.2.5 (store schema 48, code graph schema 2, extract schema 159, build abcdef123456)"
            ),
            48,
        )
        self.assertIsNone(ps.extract_devmap_store_schema("devmap 0.2.5"))
        self.assertIsNone(ps.extract_devmap_store_schema(""))

    def test_corpus_tier_and_devmap_store_schema_written_to_summary(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out = _run(
                Path(tmp),
                stale=False,
                extra_args=["--corpus-tier", "large"],
                tool_version="devmap 0.2.5 (store schema 48, code graph schema 2, build abcdef123456)",
            )
            summary = json.loads((out / "summary.json").read_text())
            provenance = json.loads((out / "provenance.json").read_text())
            self.assertEqual(summary["corpus_tier"], "large")
            self.assertEqual(provenance["settings"]["corpus_tier"], "large")
            self.assertNotIn("devmap_store_schema", summary)

        with tempfile.TemporaryDirectory() as tmp:
            out = _run(Path(tmp), stale=False)
            summary = json.loads((out / "summary.json").read_text())
            self.assertNotIn("corpus_tier", summary)
            self.assertNotIn("devmap_store_schema", summary)

    def test_devmap_store_schema_extracted_from_devmap_tool_entry(self) -> None:
        self.assertEqual(
            ps.resolve_devmap_store_schema(
                {"devmap": {"version": "devmap 0.2.5 (store schema 48, build 1234567890ab)"}},
                {},
            ),
            48,
        )
        self.assertEqual(
            ps.resolve_devmap_store_schema(
                {"devmap": {"version": "0.2.5"}},
                {"devmap": {"*": {"version": "devmap 0.2.5 (store schema 48, build 1234567890ab)"}}},
            ),
            48,
        )
        self.assertIsNone(ps.resolve_devmap_store_schema({"codegraph": {"version": "1.6.7"}}, {}))


if __name__ == "__main__":
    unittest.main()
