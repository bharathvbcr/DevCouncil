"""Negative controls for the benchmark's evidence and process boundaries."""
import hashlib
import json
import os
import shutil
from pathlib import Path
import stat
import sys
import tempfile
import subprocess
import signal
import time
import unittest
from unittest.mock import patch

from adapters import PeerContext, get_plugin
from competition_bench import (
    Recorder,
    ask_callers,
    ARMS, Adapter, BenchError, MCP, Recorder, TOOLS, accuracy_mode, bench_env,
    bootstrap_median_ci, callers_projection, check_host_load,
    classify_latency_difference, compute_noise_floor, counterbalanced_orders,
    edit_latency, fixture_sources, latency_mode, load_scip_manifest, main as bench_main,
    measure_cbm_store_bytes, parse_args,
    parse_perf_instructions, qualify_search, run_rounds,
    score_stratified_callers, search_projection, source_guard, stop,
    summarize_latency, validate_custom_peers,
)
import ground_truth
import scip_oracle


class ProjectionTests(unittest.TestCase):
    def test_malformed_cbm_row_is_unverified(self):
        record = {"ok": True}
        native = {"cols": ["name"], "groups": [{"file": "x.py", "rows": [[]]}], "has_more": False}
        result = qualify_search(record, "cbm", native, set())
        self.assertEqual(record["semantic_status"], "unverified")
        self.assertEqual(result["status"], "unverified")

    def test_empty_success_does_not_qualify_a_positive_timing(self):
        record = {"ok": True}
        native = {"items": [], "truncated": False, "resolution": "Available",
                  "total": 0, "shown": 0, "hidden": 0}
        result = qualify_search(record, "devmap", native, {("target.py", "leaf")})
        self.assertFalse(result["passed"])
        self.assertEqual(record["semantic_status"], "incorrect")

    def test_unavailable_devmap_cannot_prove_absence(self):
        with self.assertRaises(BenchError):
            search_projection("devmap", {"items": [], "truncated": False,
                                        "resolution": "Unavailable"})

    def test_hidden_devmap_rows_prevent_negative_proof(self):
        result = {"items": [], "truncated": False, "resolution": "Available",
                  "total": 100, "shown": 0, "hidden": 100}
        self.assertTrue(search_projection("devmap", result)[1])

    def test_malformed_results_cannot_prove_absence(self):
        for tool in ("devmap", "codegraph", "cbm"):
            with self.subTest(tool=tool), self.assertRaises(BenchError):
                search_projection(tool, {"error": "unavailable"})

    def test_devmap_cap_and_namesake_remain_visible(self):
        rows, incomplete = search_projection("devmap", {"items": [
            {"symbol_name": "leaf", "file_path": "other.py", "source_span": "def expected(): pass"}
        ], "truncated": True, "resolution": "Available", "total": 2, "shown": 1, "hidden": 1})
        self.assertEqual(rows, {("other.py", "leaf")})
        self.assertTrue(incomplete)

    def test_cbm_zero_and_cap_are_distinct(self):
        empty = {"groups": [], "cols": ["name"], "has_more": False}
        self.assertEqual(search_projection("cbm", empty), (set(), False))
        empty["has_more"] = True
        self.assertEqual(search_projection("cbm", empty), (set(), True))

    def test_codegraph_native_count_must_match_parsed_rows(self):
        text = "**Search Results (1 found)**\n\n**leaf** (function)\nsrc/x.py:1\n`() `\n"
        native = {"content": [{"type": "text", "text": text}]}
        self.assertEqual(search_projection("codegraph", native), ({("src/x.py", "leaf")}, False))
        native["content"][0]["text"] = text.replace("(1 found)", "(2 found)")
        with self.assertRaises(BenchError):
            search_projection("codegraph", native)

    def test_cli_limit_cannot_be_complete_coverage(self):
        rows = [{"node": {"name": f"f{i}", "filePath": "x.py"}} for i in range(100)]
        self.assertTrue(search_projection("codegraph", rows)[1])

    def test_ground_truth_definitions_and_callers_are_in_source(self):
        for filename, source in fixture_sources().items():
            language = Path(filename).stem
            self.assertEqual(source.count(f"audit_{language}_leaf"), 2)
            self.assertEqual(source.count(f"audit_{language}_caller"), 1)
        compile(fixture_sources()["python.py"], "python.py", "exec")


class ProcessTests(unittest.TestCase):
    def test_fast_oversized_output_cannot_be_a_success(self):
        for fd in (1, 2):
            with self.subTest(fd=fd), tempfile.TemporaryDirectory() as temp, patch("competition_bench.MAX_RESPONSE", 1024):
                root = Path(temp)
                program = f"import os;os.write({fd},b'x'*2048)"
                result = Recorder(root).command("oversized", [sys.executable, "-c", program], root, os.environ.copy())
                self.assertTrue(result["output_limited"])
                self.assertFalse(result["ok"])

    def test_mcp_notification_flood_cannot_evade_aggregate_budget(self):
        with tempfile.TemporaryDirectory() as temp, patch("competition_bench.MAX_RESPONSE", 1024):
            root = Path(temp)
            program = ("import sys,json,time; r=json.loads(sys.stdin.readline()); "
                       "[(print(json.dumps({'jsonrpc':'2.0','method':'notice','params':{'message':'x'*100}}),flush=True),time.sleep(0.005)) for _ in range(40)]; "
                       "print(json.dumps({'jsonrpc':'2.0','id':r['id'],'result':{}}),flush=True)")
            session = MCP([sys.executable, "-c", program], root, os.environ.copy(), root / "mcp.stderr")
            try:
                with self.assertRaisesRegex(BenchError, "budget"):
                    session.request("tools/list", {}, timeout=1)
            finally:
                session.close()

    def test_mcp_stderr_budget_is_checked_before_success(self):
        with tempfile.TemporaryDirectory() as temp, patch("competition_bench.MAX_RESPONSE", 1024):
            root = Path(temp)
            program = ("import os,sys,json; r=json.loads(sys.stdin.readline()); os.write(2,b'x'*2048); "
                       "print(json.dumps({'jsonrpc':'2.0','id':r['id'],'result':{}}),flush=True)")
            session = MCP([sys.executable, "-c", program], root, os.environ.copy(), root / "mcp.stderr")
            try:
                with self.assertRaisesRegex(BenchError, "budget"):
                    session.request("tools/list", {}, timeout=1)
            finally:
                session.close()

    def test_corpus_change_invalidates_successful_campaign(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            with self.assertRaisesRegex(BenchError, "comparative timings invalid"):
                with source_guard(root, [{"path": "missing.py", "sha256": "unused"}], root):
                    pass

    def test_source_preservation_is_reported_on_failure(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            with self.assertRaises(RuntimeError):
                with source_guard(root, [{"path": "missing.py", "sha256": "unused"}], root):
                    raise RuntimeError("index failed")
            import json
            result = json.loads((root / "source-verification.json").read_text())
            self.assertEqual(result["checked"], 1)
            self.assertEqual(result["mismatches"][0]["path"], "missing.py")

    def test_mcp_error_frames_are_retained(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            code = "import sys,json; r=json.loads(sys.stdin.readline()); print(json.dumps({'jsonrpc':'2.0','id':r['id'],'error':{'code':-32603,'message':'failed'}}),flush=True)"
            session = MCP([sys.executable, "-c", code], root, os.environ.copy(), root / "mcp.stderr")
            try:
                with self.assertRaisesRegex(BenchError, "failed"):
                    session.request("tools/list", {}, timeout=1)
            finally:
                session.close()
            self.assertIn('"error"', (root / "mcp.frames.jsonl").read_text())

    @unittest.skipUnless(hasattr(os, "fork"), "requires Unix process groups")
    def test_exited_leader_does_not_leave_live_workers(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            program = ("import os,time,pathlib,signal; child=os.fork(); "
                       "pathlib.Path('child').write_text(str(child)) if child else None; "
                       "os._exit(0) if child else None; "
                       "signal.signal(signal.SIGTERM,lambda *_: (pathlib.Path('terminated').touch(),os._exit(0))); "
                       "pathlib.Path('ready').touch(); time.sleep(60)")
            process = subprocess.Popen([sys.executable, "-c", program], cwd=root, start_new_session=True)
            process.wait(timeout=2)
            child = int((root / "child").read_text())
            try:
                deadline = time.monotonic() + 2
                while not (root / "ready").exists() and time.monotonic() < deadline:
                    time.sleep(0.01)
                stop(process)
                deadline = time.monotonic() + 2
                while not (root / "terminated").exists() and time.monotonic() < deadline:
                    time.sleep(0.01)
                self.assertTrue((root / "terminated").exists(), "orphan worker survived leader exit")
            finally:
                try:
                    os.kill(child, signal.SIGKILL)
                except ProcessLookupError:
                    pass

    def test_failed_process_is_retained_and_never_read_as_a_pass(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            recorder = Recorder(root)
            result = recorder.command("failed", [sys.executable, "-c", "print('{}');raise SystemExit(7)"], root, os.environ.copy())
            self.assertEqual(result["exit_code"], 7)
            self.assertFalse(result["ok"])
            self.assertTrue((root / result["stdout"]).is_file())
            with self.assertRaises(BenchError):
                recorder.read(result)

    def test_timeout_is_reaped_and_retained(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            result = Recorder(root).command("timeout", [sys.executable, "-c", "import time;time.sleep(60)"], root, os.environ.copy(), timeout=0.05)
            self.assertTrue(result["timed_out"])
            self.assertFalse(result["ok"])
            self.assertIsNotNone(result["exit_code"])

    def test_mcp_eof_cannot_be_empty_success(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            session = MCP([sys.executable, "-c", "import sys;sys.stdin.readline()"], root, os.environ.copy(), root / "stderr")
            try:
                with self.assertRaisesRegex(BenchError, "stdout closed"):
                    session.request("tools/list", {}, timeout=1)
            finally:
                session.close()
            self.assertIsNotNone(session.process.poll())


class ScheduleTests(unittest.TestCase):
    def test_every_arm_takes_every_position_equally_often(self):
        for arms in (["a", "b"], ["a", "b", "c"], ["a", "b", "c", "d"]):
            for blocks in (1, 2, 3):
                with self.subTest(arms=arms, blocks=blocks):
                    orders = counterbalanced_orders(arms, len(arms) * blocks)
                    self.assertEqual(len(orders), len(arms) * blocks)
                    for order in orders:
                        self.assertEqual(sorted(order), sorted(arms))
                    for position in range(len(arms)):
                        counts = {arm: sum(order[position] == arm for order in orders) for arm in arms}
                        self.assertEqual(set(counts.values()), {blocks}, counts)

    def test_two_arms_are_abba(self):
        self.assertEqual(counterbalanced_orders(["a", "b"], 4),
                         [["a", "b"], ["b", "a"], ["b", "a"], ["a", "b"]])

    def test_a_partial_block_is_refused(self):
        for arms, rounds in ((["a", "b"], 3), (["a", "b", "c"], 4), (["a"], 0), ([], 2)):
            with self.subTest(arms=arms, rounds=rounds), self.assertRaises(BenchError):
                counterbalanced_orders(arms, rounds)

    def test_recorded_order_is_the_executed_order(self):
        orders = counterbalanced_orders(["a", "b", "c"], 6)
        calls = []
        executed = run_rounds(orders, lambda arm, round_index, position: calls.append((round_index, position, arm)))
        self.assertEqual(executed, orders)
        self.assertEqual(calls, [(r, p, arm) for r, order in enumerate(orders) for p, arm in enumerate(order)])

    def test_a_failing_step_stops_the_schedule_rather_than_skipping(self):
        def step(arm, round_index, position):
            if round_index == 1:
                raise BenchError("boom")
        with self.assertRaises(BenchError):
            run_rounds(counterbalanced_orders(["a", "b"], 4), step)


class LatencySummaryTests(unittest.TestCase):
    def sample(self, arm, ms, position, verified=True, scenario="edit"):
        return {"arm": arm, "scenario": scenario, "position": position, "wall_ms": ms, "verified": verified}

    def test_min_median_n_cover_verified_samples_only(self):
        summary = summarize_latency([
            self.sample("a", 30.0, 0), self.sample("a", 10.0, 1), self.sample("a", 20.0, 0),
            self.sample("a", 1.0, 1, verified=False), self.sample("b", 5.0, 0, scenario="restore")])
        cell = summary["a/edit"]
        self.assertEqual((cell["n"], cell["min_ms"], cell["median_ms"], cell["max_ms"], cell["failed"]),
                         (3, 10.0, 20.0, 30.0, 1))
        self.assertEqual(cell["by_position"]["0"]["n"], 2)
        self.assertEqual(cell["by_position"]["0"]["median_ms"], 25.0)
        self.assertEqual(cell["by_position"]["1"]["min_ms"], 10.0)
        self.assertEqual(summary["b/restore"]["n"], 1)

    def test_a_cell_with_only_failures_has_no_timing(self):
        cell = summarize_latency([self.sample("a", 1.0, 0, verified=False)])["a/edit"]
        self.assertEqual((cell["n"], cell["min_ms"], cell["median_ms"], cell["failed"]), (0, None, None, 1))


class GroundTruthTests(unittest.TestCase):
    def test_generation_is_deterministic_per_seed(self):
        self.assertEqual(ground_truth.sources(7), ground_truth.sources(7))
        self.assertEqual(ground_truth.truth(7), ground_truth.truth(7))
        self.assertNotEqual(ground_truth.truth(7)["callers"], ground_truth.truth(8)["callers"])

    def test_every_truth_pair_is_a_call_in_the_generated_source(self):
        files = ground_truth.sources(11)
        planted = ground_truth.truth(11)
        pairs = 0
        for callee, rows in planted["callers"].items():
            for path, caller in rows:
                body = files[path].split(caller, 1)
                self.assertEqual(len(body), 2, (path, caller))
                # The caller's own definition line, up to the next definition.
                definition = body[1].split("\n\n", 1)[0]
                self.assertIn(callee + "()", definition, (path, caller, callee))
                callee_path = next(p for p, name in planted["definitions"] if name == callee)
                self.assertNotEqual(callee_path, path, "truth pairs are cross-file")
                pairs += 1
        self.assertEqual(pairs, len(ground_truth.LANGUAGES) * ground_truth.MODULES * ground_truth.CALLERS_PER_MODULE)

    def test_no_call_is_planted_that_the_truth_omits(self):
        files = ground_truth.sources(11)
        planted = ground_truth.truth(11)
        listed = {(path, caller, callee) for callee, rows in planted["callers"].items() for path, caller in rows}
        found = set()
        for path, text in files.items():
            for chunk in text.split("\n\n"):
                for _, name in planted["definitions"]:
                    if f"{name}()" in chunk and "caller" in chunk.split("(", 1)[0]:
                        defined = next((n for p, n in planted["definitions"] if p == path and n in chunk.split("(", 1)[0]), None)
                        if defined and defined != name:
                            found.add((path, defined, name))
        self.assertEqual(found, listed)

    def test_truth_is_kept_out_of_the_indexed_tree(self):
        with tempfile.TemporaryDirectory() as tmp:
            tree, answers = Path(tmp) / "tree", Path(tmp) / "truth.json"
            ground_truth.generate(tree, 3, answers)
            self.assertTrue(answers.exists())
            self.assertFalse(any(p.name.endswith(".json") for p in tree.rglob("*")))

    def test_score_reports_unmeasurable_ratios_as_none(self):
        self.assertEqual(ground_truth.score(set(), set())["recall"], None)
        self.assertEqual(ground_truth.score({("a", "b")}, set())["precision"], None)
        scored = ground_truth.score({("a", "x"), ("a", "y")}, {("a", "x"), ("b", "z")})
        self.assertEqual((scored["precision"], scored["recall"]), (0.5, 0.5))


class CallersProjectionTests(unittest.TestCase):
    def test_devmap_keeps_direct_calls_to_the_target_only(self):
        native = {"items": [
            {"edge_kind": "Calls", "source_file": "m1.py", "source_symbol": "m1.py::caller",
             "target_symbol": "m0.py::leaf"},
            {"edge_kind": "Imports", "source_file": "m2.py", "source_symbol": "m2.py",
             "target_symbol": "m0.py::leaf"}],
            "truncated": False, "hidden": 0, "resolution": "Available",
            "unresolved_namesakes": {"sites": [{"x": 1}]}}
        rows, incomplete, aside = callers_projection("devmap", "leaf", native)
        self.assertEqual(rows, {("m1.py", "caller")})
        self.assertFalse(incomplete)
        self.assertEqual(aside, {"non_call_edges": 1, "unresolved_namesake_sites": 1})

    def test_devmap_unavailable_cannot_score(self):
        with self.assertRaises(BenchError):
            callers_projection("devmap", "leaf", {"items": [], "truncated": False, "resolution": "Unavailable"})

    def test_codegraph_file_rows_are_set_aside_not_counted(self):
        native = {"symbol": "leaf", "callers": [
            {"name": "caller", "kind": "function", "filePath": "m1.py", "startLine": 3},
            {"name": "m1.py", "kind": "file", "filePath": "m1.py", "startLine": 1}]}
        rows, incomplete, aside = callers_projection("codegraph", "leaf", native)
        self.assertEqual(rows, {("m1.py", "caller")})
        self.assertFalse(incomplete)
        self.assertEqual(aside, {"non_function_rows": 1})

    def test_unknown_schema_is_refused(self):
        for tool in ("devmap", "codegraph", "cbm"):
            with self.subTest(tool=tool), self.assertRaises(BenchError):
                callers_projection(tool, "leaf", {"error": "x"})

    def test_cbm_callers_projection_accepts_structured_rows(self):
        native = {"callers": [{"file": "src/a.py", "name": "pkg.caller_fn"}], "has_more": False}
        rows, incomplete, _ = callers_projection("cbm", "leaf", native)
        self.assertEqual(rows, {("src/a.py", "caller_fn")})
        self.assertFalse(incomplete)


class RealPeerOutputTests(unittest.TestCase):
    """Shapes captured from the pinned peer binaries on pallets/click, trimmed.

    Each one was scored "unverified", or scored wrong, before the projection
    was corrected: a harness fault that read as a peer fault.
    """

    def test_cbm_callers_resolve_files_from_qualified_name_prefix(self):
        native = {"function": "make_context", "callers_total": 2, "callers": {
            "cols": ["name", "hop"], "groups": [
                {"qn_prefix": "click.src.click.core.Command", "rows": [["main", 1]]},
                {"qn_prefix": "click.src.click.shell_completion", "rows": [["_resolve_context", 1], ["complete", 2]]}]}}
        files = ["src/click/core.py", "src/click/shell_completion.py", "src/click/__init__.py"]
        rows, incomplete, aside = callers_projection("cbm", "make_context", native, files=files)
        self.assertEqual(rows, {("src/click/core.py", "main"), ("src/click/shell_completion.py", "_resolve_context")})
        self.assertFalse(incomplete)
        self.assertEqual(aside, {"transitive_rows": 1, "non_function_rows": 0})

    def test_codegraph_mcp_answers_in_markdown(self):
        text = ("**Callers of leaf (3 found)**\n\n- decorator (function) - src/a.py:342\n"
                "- pager (function) - src/b.py:461, 475\n- test_x.py (file) - tests/test_x.py:5 — via callback registration")
        rows, incomplete, aside = callers_projection("codegraph", "leaf", {"content": [{"type": "text", "text": text}]})
        self.assertEqual(rows, {("src/a.py", "decorator"), ("src/b.py", "pager")})
        self.assertFalse(incomplete)
        self.assertEqual(aside, {"non_function_rows": 1})
        self.assertTrue(callers_projection("codegraph", "leaf", {"native_text": text.replace("(3 found)", "(9 found)")})[1])

    def test_gitnexus_mcp_appends_a_hint_after_its_json(self):
        body = json.dumps({"status": "found", "epistemic": "exact", "symbol": {"name": "leaf", "filePath": "b.py"},
                           "incoming": {"calls": [{"name": "c1", "filePath": "a.py"}]}})
        native = {"content": [{"type": "text", "text": body + "\n\n---\n**Next:** use impact(...)"}]}
        self.assertEqual(callers_projection("gitnexus", "leaf", native)[0], {("a.py", "c1")})

    def test_gitnexus_omits_calls_for_a_symbol_without_callers(self):
        native = {"status": "found", "epistemic": "exact", "symbol": {"name": "leaf", "filePath": "b.py"}, "incoming": {}}
        self.assertEqual(callers_projection("gitnexus", "leaf", native)[0], set())

    def test_graphify_lists_every_call_line(self):
        text = "Affected nodes for _nullpager()\n- _pager_contextmanager() [calls] src/click/_termui_impl.py:L461,L475,L484\n"
        self.assertEqual(callers_projection("graphify", "_nullpager", {"native_text": text})[0],
                         {("src/click/_termui_impl.py", "_pager_contextmanager")})

    def test_graphify_mcp_neighbors_keep_incoming_calls_only(self):
        text = ("Neighbors of .leaf():\n  --> other() [calls] [EXTRACTED] at=a.py:L9\n  <-- Command [method] [EXTRACTED] at=a.py:L1\n"
                "  <-- .main() [calls] [EXTRACTED] at=a.py:L20\n  <-- test_x() [indirect_call] [INFERRED 0.85] at=t.py:L4\n"
                "  <-- Map each short name, and collect\u2026 [rationale_for] [EXTRACTED] at=a.py:L2")
        rows, _, aside = callers_projection("graphify", "leaf", {"content": [{"type": "text", "text": text}]})
        self.assertEqual(rows, {("a.py", "main")})
        self.assertEqual(aside, {"non_call_edges": 3})

    def test_cbm_prefix_that_matches_no_file_is_unverified(self):
        native = {"callers": {"cols": ["name", "hop"], "groups": [{"qn_prefix": "click.gone", "rows": [["x", 1]]}]}}
        with self.assertRaises(BenchError):
            callers_projection("cbm", "leaf", native, files=["src/a.py"])

    def test_cbm_prefix_that_matches_two_files_is_unverified(self):
        native = {"callers": {"cols": ["name", "hop"], "groups": [{"qn_prefix": "p.src.a", "rows": [["x", 1]]}]}}
        with self.assertRaises(BenchError):
            callers_projection("cbm", "leaf", native, files=["src/a.py", "src/a.ts"])

    def test_graphify_method_callers_header_has_a_leading_dot(self):
        text = ("Affected nodes for .make_context()\nRelations: calls\nDepth: 1\n"
                "- .main() [calls] src/click/core.py:L1997\n"
                "- _resolve_context() [calls] src/click/shell_completion.py:L709\n")
        rows, _, _ = callers_projection("graphify", "make_context", {"native_text": text})
        self.assertEqual(rows, {("src/click/core.py", "main"), ("src/click/shell_completion.py", "_resolve_context")})

    def test_graphify_search_strips_the_method_dot(self):
        text = "Node: .make_context()\n  ID:        x\n  Source:    src/click/core.py L1345\n"
        self.assertEqual(search_projection("graphify", {"native_text": text}),
                         ({("src/click/core.py", "make_context")}, False))

    def test_gortex_overload_suffix_is_not_part_of_the_name(self):
        native = {"edges": [{
            "from": "click/src/click/core.py::Command.main_L1921", "kind": "calls", "line": 1997,
            "to": "click/src/click/core.py::Command.make_context"}],
            "nodes": [{"id": "click/src/click/core.py::Command.main_L1921", "repo_prefix": "click"}]}
        rows, _, _ = callers_projection("gortex", "make_context", native)
        self.assertEqual(rows, {("src/click/core.py", "main")})

    def test_serena_symbols_and_references(self):
        found = json.dumps([{"name_path": "Command/make_context", "kind": "Method",
                             "relative_path": "src/click/core.py", "body_location": {"start_line": 1344}}])
        native = {"content": [{"type": "text", "text": found}], "structuredContent": {"result": found}}
        self.assertEqual(search_projection("serena", native), ({("src/click/core.py", "make_context")}, False))
        refs = json.dumps({"src/click/core.py": {
            "Method": [{"name_path": "Command/main"}, {"name_path": "Group/invoke"}],
            "Variable": [{"name_path": "Group/invoke/sub_ctx"}, {"name_path": "Command/parse/opts"}]},
            "src/click/shell_completion.py": {"Function": [{"name_path": "_resolve_context"}]}})
        native = {"content": [{"type": "text", "text": refs}], "structuredContent": {"result": refs}}
        rows, incomplete, aside = callers_projection("serena", "make_context", native)
        self.assertEqual(rows, {("src/click/core.py", "main"), ("src/click/core.py", "invoke"),
                                ("src/click/core.py", "parse"),  # opts = make_context(...) inside parse
                                ("src/click/shell_completion.py", "_resolve_context")})
        self.assertFalse(incomplete)
        self.assertEqual(aside, {"non_function_rows": 0})


def _pb_varint(value: int) -> bytes:
    out = bytearray()
    if value < 0:
        value += 1 << 32
    while True:
        byte = value & 0x7F
        value >>= 7
        if value:
            out.append(byte | 0x80)
        else:
            out.append(byte)
            break
    return bytes(out)


def _pb_len(field_num: int, payload: bytes) -> bytes:
    return _pb_varint((field_num << 3) | 2) + _pb_varint(len(payload)) + payload


def _pb_varint_field(field_num: int, value: int) -> bytes:
    return _pb_varint((field_num << 3) | 0) + _pb_varint(value)


def _pb_packed_int32(field_num: int, values: list[int]) -> bytes:
    return _pb_len(field_num, b"".join(_pb_varint(v) for v in values))


def _encode_scip_index(documents: list[dict]) -> bytes:
    chunks = []
    for doc in documents:
        doc_bytes = bytearray()
        doc_bytes += _pb_len(1, doc["relative_path"].encode())
        doc_bytes += _pb_len(4, doc.get("language", "").encode())
        for occ in doc.get("occurrences", []):
            occ_bytes = bytearray()
            occ_bytes += _pb_packed_int32(1, occ["range"])
            occ_bytes += _pb_len(2, occ["symbol"].encode())
            if occ.get("symbol_roles"):
                occ_bytes += _pb_varint_field(3, occ["symbol_roles"])
            if occ.get("enclosing_range"):
                occ_bytes += _pb_packed_int32(7, occ["enclosing_range"])
            doc_bytes += _pb_len(2, bytes(occ_bytes))
        for info in doc.get("symbols", []):
            info_bytes = bytearray()
            info_bytes += _pb_len(1, info["symbol"].encode())
            for rel in info.get("relationships", []):
                rel_bytes = bytearray()
                rel_bytes += _pb_len(1, rel["symbol"].encode())
                if rel.get("is_implementation"):
                    rel_bytes += _pb_varint_field(3, 1)
                info_bytes += _pb_len(4, bytes(rel_bytes))
            if info.get("kind"):
                info_bytes += _pb_varint_field(5, info["kind"])
            if info.get("display_name"):
                info_bytes += _pb_len(6, info["display_name"].encode())
            doc_bytes += _pb_len(3, bytes(info_bytes))
        chunks.append(_pb_len(2, bytes(doc_bytes)))
    return b"".join(chunks)


SCIP_FIXTURES = Path(__file__).resolve().parent / "testdata" / "scip"


class RealScipIndexTests(unittest.TestCase):
    """Indexes written by the real indexers, so the decoder is held to scip.proto
    rather than to an encoder written alongside it."""

    def _edges(self, name: str, language: str) -> set[tuple[str, str]]:
        index = scip_oracle.load_scip_index(SCIP_FIXTURES / name)
        truth = scip_oracle.extract_caller_truth(index, language=language)
        return {(e["caller"]["symbol"], e["callee"]["symbol"]) for e in truth["edges"]}

    def test_real_scip_python_index(self):
        # Impl() resolves to the class symbol, which is not a callable descriptor.
        self.assertEqual(self._edges("scip-python-0.6.8.scip", "python"), {
            ("__init__", "leaf"), ("handle", "leaf"), ("entry", "handle"), ("entry", "leaf"),
        })

    def test_scip_peer_searches_definitions_in_a_real_index(self):
        with tempfile.TemporaryDirectory() as directory:
            state = Path(directory)
            shutil.copy2(SCIP_FIXTURES / "scip-python-0.6.8.scip", state / "index.scip")
            adapter = Adapter("scip", "/usr/bin/scip-python", state, state, "p", language="python")
            found = adapter.execute_search_pipeline("leaf", None, "s", {})
            self.assertEqual(found["payload"]["definitions"], [{"file": "pkg/svc.py", "symbol": "leaf"}])

    def test_real_scip_go_index_with_typed_ranges(self):
        self.assertEqual(self._edges("scip-go-0.2.10.scip", "go"), {
            ("Handle", "leaf"), ("Entry", "Handle"), ("Entry", "leaf"),
        })


class ScipSamplingTests(unittest.TestCase):
    def _manifest(self) -> dict:
        def edge(callee: str, line: int, stratum: str = "direct") -> dict:
            return {"caller": {"file": "c.py", "symbol": f"use_{callee}", "line": 1},
                    "callee": {"file": "a.py", "symbol": callee, "line": line}, "stratum": stratum}
        return {
            "schema": scip_oracle.SCHEMA_VERSION,
            "definitions": [["a.py", "alpha", 1], ["a.py", "beta", 2], ["b.py", "beta", 9],
                            ["a.py", "gamma", 3], ["a.py", "delta", 4]],
            "edges": [edge("alpha", 1), edge("beta", 2, "namesake"), edge("gamma", 3), edge("delta", 4)],
            "unattributed_callees": [["a.py", "gamma", 3]],
        }

    def test_sample_skips_namesakes_and_callees_with_unattributed_references(self):
        sample = scip_oracle.sample_callees(self._manifest(), 10)
        self.assertEqual(set(sample["callers"]), {"alpha", "delta"})
        self.assertEqual(sample["sampling"]["eligible"], 2)

    def test_caller_in_a_file_the_indexer_never_covered_is_set_aside(self):
        manifest = {"edges": [self._manifest()["edges"][0]], "indexed_files": ["a.py", "c.py"]}
        score = score_stratified_callers(manifest, {"alpha": {
            "status": "measured", "returned": {("c.py", "use_alpha"), ("bench/x.py", "other")}}})
        self.assertEqual((score["precision"], score["recall"], score["outside_truth"]), (1.0, 1.0, 1))

    def test_sample_skips_a_name_declared_again_outside_the_index(self):
        sample = scip_oracle.sample_callees(self._manifest(), 10, declared={"alpha": 2, "delta": 1})
        self.assertEqual(set(sample["callers"]), {"delta"})

    def test_sample_skips_a_callee_passed_as_a_value(self):
        # runner.invoke(leaf) is a reference in SCIP but not a call of leaf.
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            source = "def leaf():\n    pass\ndef other():\n    pass\ndef use():\n    leaf()\n    run(leaf)\n    other()\n"
            (root / "a.py").write_text(source)
            index = {"documents": [{"relative_path": "a.py", "language": "python", "occurrences": [
                {"range": [0, 4, 8], "symbol": "x a/leaf().", "symbol_roles": 1, "enclosing_range": [0, 0, 1, 8]},
                {"range": [2, 4, 9], "symbol": "x a/other().", "symbol_roles": 1, "enclosing_range": [2, 0, 3, 8]},
                {"range": [4, 4, 7], "symbol": "x a/use().", "symbol_roles": 1, "enclosing_range": [4, 0, 7, 11]},
                {"range": [5, 4, 8], "symbol": "x a/leaf()."},
                {"range": [6, 8, 12], "symbol": "x a/leaf()."},
                {"range": [7, 4, 9], "symbol": "x a/other()."},
            ]}]}
            truth = scip_oracle.extract_caller_truth(index, language="python", source_root=root)
            self.assertEqual(truth["value_referenced_callees"], [["a.py", "leaf", 1]])
            self.assertEqual(set(scip_oracle.sample_callees(truth, 10)["callers"]), {"other"})

    def test_sample_skips_a_callee_called_from_a_function_the_index_does_not_define(self):
        # click's type_cast_value defines `convert` in three branches; scip-python
        # defines it once, so the other calls were credited to type_cast_value.
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "a.py").write_text("def leaf():\n    pass\ndef other():\n    pass\ndef cast():\n    if x:\n"
                                       "        def convert(v):\n\n            return leaf()\n    return other()\n")
            index = {"documents": [{"relative_path": "a.py", "language": "python", "occurrences": [
                {"range": [0, 4, 8], "symbol": "x a/leaf().", "symbol_roles": 1, "enclosing_range": [0, 0, 1, 8]},
                {"range": [2, 4, 9], "symbol": "x a/other().", "symbol_roles": 1, "enclosing_range": [2, 0, 3, 8]},
                {"range": [4, 4, 8], "symbol": "x a/cast().", "symbol_roles": 1, "enclosing_range": [4, 0, 9, 18]},
                {"range": [8, 19, 23], "symbol": "x a/leaf()."},
                {"range": [9, 11, 16], "symbol": "x a/other()."},
            ]}]}
            truth = scip_oracle.extract_caller_truth(index, language="python", source_root=root)
            self.assertEqual(truth["unattributed_callees"], [["a.py", "leaf", 1]])
            self.assertEqual([edge["caller"]["symbol"] for edge in truth["edges"]], ["cast"])

    def test_sample_skips_a_callee_used_in_a_decorator(self):
        # skipif(not leaf()) runs at module level, but the indexer's span for the test
        # starts at the decorator, so it would name the test as the caller.
        index = {"documents": [{"relative_path": "a.py", "language": "python", "occurrences": [
            {"range": [0, 4, 8], "symbol": "x a/leaf().", "symbol_roles": 1, "enclosing_range": [0, 0, 1, 8]},
            {"range": [2, 8, 12], "symbol": "x a/leaf()."},
            {"range": [3, 4, 8], "symbol": "x a/test().", "symbol_roles": 1, "enclosing_range": [2, 0, 4, 8]},
        ]}]}
        truth = scip_oracle.extract_caller_truth(index, language="python")
        self.assertEqual((truth["edges"], truth["unattributed_callees"]), ([], [["a.py", "leaf", 1]]))

    def test_sample_skips_a_callee_with_a_use_the_indexer_could_not_resolve(self):
        # Without `src` on its path scip-python names the package differently in the
        # tests, so their calls point at a symbol nothing defines. A file outside the
        # build has no index at all. Both would turn a tool's right answer into a wrong one.
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            subprocess.run(["git", "init", "-q", "."], cwd=root, check=True)
            (root / "a.py").write_text("def leaf():\n    pass\ndef other():\n    pass\ndef lone():\n    pass\n"
                                       "def use():\n    leaf(); other(); lone()\n")
            (root / "t.py").write_text("def test():\n    m.leaf()\n    # lone() is only mentioned here\n")
            (root / "windows.py").write_text("def win():\n    other()\n")
            subprocess.run(["git", "add", "."], cwd=root, check=True)
            define = lambda line, end, name: {"range": [line, 4, end], "symbol": f"s python p 1 `src.a`/{name}().",
                                              "symbol_roles": 1, "enclosing_range": [line, 0, line + 1, 30]}
            index = {"documents": [
                {"relative_path": "a.py", "language": "python", "occurrences": [
                    define(0, 8, "leaf"), define(2, 9, "other"), define(4, 8, "lone"), define(6, 7, "use"),
                    {"range": [7, 4, 8], "symbol": "s python p 1 `src.a`/leaf()."},
                    {"range": [7, 12, 17], "symbol": "s python p 1 `src.a`/other()."},
                    {"range": [7, 21, 25], "symbol": "s python p 1 `src.a`/lone()."}]},
                {"relative_path": "t.py", "language": "python", "occurrences": [
                    {**define(0, 8, "test"), "symbol": "s python p 1 t/test()."},
                    {"range": [1, 6, 10], "symbol": "s python p 1 `a`/leaf()."}]},
            ]}
            self.assertEqual(scip_oracle.unresolved_names(index, root, "python"), {"leaf", "other"})
            truth = scip_oracle.extract_caller_truth(index, language="python", source_root=root)
            truth["unresolved_names"] = sorted(scip_oracle.unresolved_names(index, root, "python"))
            self.assertEqual(set(scip_oracle.sample_callees(truth, 10)["callers"]), {"lone"})

    def test_sample_is_deterministic_and_bounded(self):
        first = scip_oracle.sample_callees(self._manifest(), 1)
        self.assertEqual(first, scip_oracle.sample_callees(self._manifest(), 1))
        self.assertEqual(len(first["callers"]), 1)

    def test_manifest_without_verified_indexer_digest_is_refused(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "truth.json"
            manifest = {**self._manifest(), "indexer": {"name": "scip-python", "version": "0.6.48", "sha256": None}}
            path.write_text(json.dumps(manifest))
            with self.assertRaisesRegex(BenchError, "digest"):
                load_scip_manifest(path)
            manifest["indexer"]["sha256"] = "a" * 64
            path.write_text(json.dumps(manifest))
            self.assertEqual(len(load_scip_manifest(path)["edges"]), 4)


class ScipOracleTests(unittest.TestCase):
    def _sample_scip_docs(self) -> list[dict]:
        return [
            {
                "language": "python",
                "relative_path": "./src/service.py",
                "symbols": [
                    {"symbol": "scip-python python demo 0.1 `src/service`/direct_target().", "kind": 17, "display_name": "direct_target"},
                    {"symbol": "scip-python python demo 0.1 `src/service`/parse().", "kind": 17, "display_name": "parse"},
                    {"symbol": "scip-python python demo 0.1 `src/service`/Handler#handle().", "kind": 66, "display_name": "handle"},
                    {"symbol": "scip-python python demo 0.1 `src/service`/ImplHandler#handle().", "kind": 26, "display_name": "handle",
                     "relationships": [{"symbol": "scip-python python demo 0.1 `src/service`/Handler#handle().", "is_implementation": True}]},
                    {"symbol": "scip-python python demo 0.1 `src/service`/entry().", "kind": 17, "display_name": "entry"},
                ],
                "occurrences": [
                    {"range": [1, 4, 17], "enclosing_range": [1, 0, 3, 0],
                     "symbol": "scip-python python demo 0.1 `src/service`/direct_target().", "symbol_roles": scip_oracle.ROLE_DEFINITION},
                    {"range": [5, 4, 9], "enclosing_range": [5, 0, 7, 0],
                     "symbol": "scip-python python demo 0.1 `src/service`/parse().", "symbol_roles": scip_oracle.ROLE_DEFINITION},
                    {"range": [9, 8, 14], "enclosing_range": [9, 4, 11, 0],
                     "symbol": "scip-python python demo 0.1 `src/service`/Handler#handle().", "symbol_roles": scip_oracle.ROLE_DEFINITION},
                    {"range": [13, 8, 14], "enclosing_range": [13, 4, 15, 0],
                     "symbol": "scip-python python demo 0.1 `src/service`/ImplHandler#handle().", "symbol_roles": scip_oracle.ROLE_DEFINITION},
                    {"range": [17, 4, 9], "enclosing_range": [17, 0, 23, 0],
                     "symbol": "scip-python python demo 0.1 `src/service`/entry().", "symbol_roles": scip_oracle.ROLE_DEFINITION},
                    # Calls inside entry()
                    {"range": [18, 4, 17], "symbol": "scip-python python demo 0.1 `src/service`/direct_target().", "symbol_roles": 0},
                    {"range": [19, 4, 9], "symbol": "scip-python python demo 0.1 `src/service`/parse().", "symbol_roles": 0},
                    {"range": [20, 4, 10], "symbol": "scip-python python demo 0.1 `src/service`/Handler#handle().", "symbol_roles": 0},
                    # Import should not be counted as a caller edge
                    {"range": [0, 0, 10], "symbol": "scip-python python demo 0.1 `src/service`/direct_target().", "symbol_roles": scip_oracle.ROLE_IMPORT},
                ],
            },
            {
                "language": "python",
                "relative_path": "src/other.py",
                "symbols": [
                    {"symbol": "scip-python python demo 0.1 `src/other`/parse().", "kind": 17, "display_name": "parse"},
                ],
                "occurrences": [
                    {"range": [0, 4, 9], "enclosing_range": [0, 0, 2, 0],
                     "symbol": "scip-python python demo 0.1 `src/other`/parse().", "symbol_roles": scip_oracle.ROLE_DEFINITION},
                ],
            },
        ]

    def test_binary_protobuf_and_json_scip_produce_identical_stratified_manifest(self):
        docs = self._sample_scip_docs()
        binary_data = _encode_scip_index(docs)
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            scip_bin = root / "index.scip"
            scip_json = root / "index.scip.json"
            scip_bin.write_bytes(binary_data)
            scip_json.write_text(json.dumps({"documents": docs}))

            from_bin = scip_oracle.extract_caller_truth(scip_oracle.load_scip_index(scip_bin), language="python")
            from_json = scip_oracle.extract_caller_truth(scip_oracle.load_scip_index(scip_json), language="python")
            self.assertEqual(from_bin, from_json)

        self.assertEqual(from_bin["schema"], scip_oracle.SCHEMA_VERSION)
        self.assertEqual(from_bin["counts"]["edges"], 3)
        self.assertEqual(from_bin["counts"]["by_stratum"], {"direct": 1, "namesake": 1, "interface": 1})
        strata = {e["callee"]["symbol"]: e["stratum"] for e in from_bin["edges"]}
        self.assertEqual(strata, {"direct_target": "direct", "parse": "namesake", "handle": "interface"})
        # Paths normalized without ./ and lines are 1-indexed.
        for edge in from_bin["edges"]:
            self.assertEqual(edge["caller"]["file"], "src/service.py")
            self.assertEqual(edge["caller"]["symbol"], "entry")
            self.assertEqual(edge["caller"]["line"], 18)

    def test_truth_manifest_refuses_path_inside_indexed_repo(self):
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp) / "repo"
            repo.mkdir()
            outside = Path(tmp) / "truth.json"
            inside = repo / "truth.json"
            manifest_data = scip_oracle.extract_caller_truth({"documents": self._sample_scip_docs()}, language="python")
            with self.assertRaisesRegex(BenchError, "outside the indexed repository"):
                scip_oracle.write_truth_manifest(manifest_data, inside, repo_root=repo)
            written = scip_oracle.write_truth_manifest(manifest_data, outside, repo_root=repo)
            self.assertTrue(written.is_file())

    def test_verify_binary_sha256_enforces_exact_digest(self):
        with tempfile.TemporaryDirectory() as tmp:
            binary = Path(tmp) / "indexer"
            binary.write_bytes(b"pinned-indexer-v1")
            expected = hashlib.sha256(b"pinned-indexer-v1").hexdigest()
            self.assertEqual(scip_oracle.verify_binary_sha256(binary, expected), expected)
            with self.assertRaisesRegex(BenchError, "mismatch"):
                scip_oracle.verify_binary_sha256(binary, "0" * 64)
            with self.assertRaisesRegex(BenchError, "invalid pinned SHA-256"):
                scip_oracle.verify_binary_sha256(binary, "not-a-sha")

    def test_generate_repo_oracle_uses_pinned_indexers_sha256_fallback(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            binary = root / "fake_scip_python"
            binary.write_bytes(b"#!/bin/sh\nexit 0\n")
            binary.chmod(binary.stat().st_mode | stat.S_IEXEC)
            with patch.dict(scip_oracle.PINNED_INDEXERS["python"], {"sha256": "0" * 64}):
                with self.assertRaisesRegex(BenchError, "SHA-256 mismatch"):
                    scip_oracle.generate_repo_oracle(
                        {"name": "demo", "language": "python", "path": str(root), "commit": "a" * 40},
                        {"binary": str(binary)},
                        root / "work",
                        root / "out.json",
                    )

    def test_multi_language_merge_scales_past_200_edges(self):
        manifests = []
        for lang in ("python", "go", "rust", "typescript"):
            symbols = []
            occurrences = []
            for i in range(60):
                callee_sym = f"scip-{lang} pkg demo 1.0 mod/fn_{i}()."
                caller_sym = f"scip-{lang} pkg demo 1.0 mod/caller_{i}()."
                symbols.append({"symbol": callee_sym, "kind": 17, "display_name": f"fn_{i}"})
                symbols.append({"symbol": caller_sym, "kind": 17, "display_name": f"caller_{i}"})
                base = i * 10
                occurrences.append({"range": [base, 0, 5], "enclosing_range": [base, 0, base + 2, 0],
                                    "symbol": callee_sym, "symbol_roles": scip_oracle.ROLE_DEFINITION})
                occurrences.append({"range": [base + 4, 0, 8], "enclosing_range": [base + 4, 0, base + 8, 0],
                                    "symbol": caller_sym, "symbol_roles": scip_oracle.ROLE_DEFINITION})
                occurrences.append({"range": [base + 5, 4, 9], "symbol": callee_sym, "symbol_roles": 0})
            doc = {"language": lang, "relative_path": f"src/mod.{lang}", "symbols": symbols, "occurrences": occurrences}
            manifests.append(scip_oracle.extract_caller_truth({"documents": [doc]}, language=lang))
        merged = scip_oracle.merge_manifests(manifests)
        self.assertEqual(merged["counts"]["edges"], 240)
        self.assertGreaterEqual(merged["counts"]["edges"], 200)


class AccuracyScoringTests(unittest.TestCase):
    def _manifest(self) -> dict:
        return {
            "schema": scip_oracle.SCHEMA_VERSION, "indexer": {"name": "fixture", "sha256": "0" * 64},
            "edges": [
                {"caller": {"file": "a.py", "symbol": "c1", "line": 10},
                 "callee": {"file": "b.py", "symbol": "direct_fn", "line": 2},
                 "stratum": "direct", "language": "python"},
                {"caller": {"file": "a.py", "symbol": "c2", "line": 20},
                 "callee": {"file": "b.py", "symbol": "parse", "line": 5},
                 "stratum": "namesake", "language": "python"},
                {"caller": {"file": "a.py", "symbol": "c3", "line": 30},
                 "callee": {"file": "b.py", "symbol": "handle", "line": 8},
                 "stratum": "interface", "language": "python"},
            ],
        }

    def test_load_scip_manifest_rejects_invalid_schema_or_stratum(self):
        with tempfile.TemporaryDirectory() as tmp:
            p = Path(tmp) / "bad.json"
            p.write_text(json.dumps({"schema": "wrong/v0", "edges": []}))
            with self.assertRaisesRegex(BenchError, "unsupported SCIP manifest"):
                load_scip_manifest(p)
            p.write_text(json.dumps({"schema": scip_oracle.SCHEMA_VERSION, "indexer": {"name": "fixture", "sha256": "0" * 64}, "edges": [
                {"caller": {"file": "a.py", "symbol": "c"}, "callee": {"file": "b.py", "symbol": "d"}, "stratum": "bogus"}
            ]}))
            with self.assertRaisesRegex(BenchError, "invalid edge stratum"):
                load_scip_manifest(p)

    def test_stratified_precision_recall_f1_and_unverified_cells(self):
        obs = {
            "direct_fn": {"status": "measured", "returned": {("./a.py", "c1")}, "incomplete": False},
            "parse": {"status": "measured", "returned": {("a.py", "c2"), ("z.py", "extra")}, "incomplete": False},
            "handle": {"status": "unverified", "error": "schema error"},
        }
        scored = score_stratified_callers(self._manifest(), obs)
        self.assertEqual(scored["status"], "partially_unverified")
        self.assertEqual(scored["unverified_cells"], 1)
        self.assertEqual(scored["by_stratum"]["direct"]["precision"], 1.0)
        self.assertEqual(scored["by_stratum"]["direct"]["recall"], 1.0)
        self.assertEqual(scored["by_stratum"]["direct"]["f1"], 1.0)
        self.assertAlmostEqual(scored["by_stratum"]["namesake"]["precision"], 0.5)
        self.assertAlmostEqual(scored["by_stratum"]["namesake"]["recall"], 1.0)
        self.assertAlmostEqual(scored["by_stratum"]["namesake"]["f1"], 2 / 3)
        self.assertEqual(scored["by_stratum"]["interface"]["unverified_cells"], 1)
        self.assertIsNone(scored["by_stratum"]["interface"]["precision"])

    def test_accuracy_mode_scores_cli_and_mcp_against_scip_manifest(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo = root / "repo"
            repo.mkdir()
            (repo / "a.py").write_text("def c1():\n    return direct_fn()\n")
            (repo / "b.py").write_text("def direct_fn():\n    return 1\n")
            subprocess.run(["git", "init", "-q"], cwd=repo, check=True)
            subprocess.run(["git", "config", "user.email", "test@example.com"], cwd=repo, check=True)
            subprocess.run(["git", "config", "user.name", "Test"], cwd=repo, check=True)
            subprocess.run(["git", "add", "a.py", "b.py"], cwd=repo, check=True)
            subprocess.run(["git", "commit", "-q", "-m", "init"], cwd=repo, check=True)
            commit = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=repo, text=True).strip()

            manifest_path = root / "truth.json"
            manifest_path.write_text(json.dumps(self._manifest()))

            stub = root / "stub_devmap.py"
            stub.write_text(
                "#!/usr/bin/env python3\n"
                "import json, pathlib, sys\n"
                "args = sys.argv[1:]\n"
                "def impact_payload(sym):\n"
                "    mapping = {'direct_fn': ('a.py', 'c1'), 'parse': ('a.py', 'c2')}\n"
                "    items = []\n"
                "    if sym in mapping:\n"
                "        f, c = mapping[sym]\n"
                "        items.append({'edge_kind': 'Calls', 'source_file': f, 'source_symbol': f'{f}::{c}', 'target_symbol': f'b.py::{sym}'})\n"
                "    return {'items': items, 'truncated': False, 'hidden': 0, 'resolution': 'Available'}\n"
                "if '--version' in args:\n"
                "    print('stub-devmap 0.1.0')\n"
                "elif 'paths' in args:\n"
                "    r = args[-1]\n"
                "    print(json.dumps({'root': r, 'db_path': str(pathlib.Path(r).parent / 'devmap.sqlite')}))\n"
                "elif 'build' in args:\n"
                "    print(json.dumps({'ok': True}))\n"
                "elif 'impact' in args:\n"
                "    sym = args[args.index('impact') + 1]\n"
                "    print(json.dumps(impact_payload(sym)))\n"
                "elif 'mcp' in args:\n"
                "    for line in sys.stdin:\n"
                "        req = json.loads(line)\n"
                "        if 'id' not in req:\n"
                "            continue\n"
                "        m = req['method']\n"
                "        if m == 'initialize':\n"
                "            res = {'protocolVersion': '2025-11-25', 'capabilities': {}}\n"
                "        elif m == 'tools/list':\n"
                "            res = {'tools': [{'name': 'devmap_impact'}]}\n"
                "        elif m == 'tools/call':\n"
                "            sym = req['params']['arguments']['symbol']\n"
                "            res = {'structuredContent': impact_payload(sym)}\n"
                "        else:\n"
                "            res = {}\n"
                "        print(json.dumps({'jsonrpc': '2.0', 'id': req['id'], 'result': res}), flush=True)\n"
            )
            stub.chmod(stub.stat().st_mode | stat.S_IEXEC)

            out_dir = root / "out"
            out_dir.mkdir()
            cfg = {"devmap": str(stub), "repositories": [{"name": "demo", "path": str(repo), "revision": commit}]}
            args = parse_args(["accuracy", "--config", "c.json", "--out", str(out_dir), "--manifest", str(manifest_path)])
            accuracy_mode(args, cfg, out_dir, Recorder(out_dir))
            summary = json.loads((out_dir / "summary.json").read_text())
            self.assertEqual(summary["mode"], "accuracy")
            for transport in ("cli", "mcp"):
                cell = summary["cells"][f"demo/devmap/{transport}"]
                self.assertEqual(cell["by_stratum"]["direct"]["recall"], 1.0)
                self.assertEqual(cell["by_stratum"]["namesake"]["recall"], 1.0)
                self.assertEqual(cell["by_stratum"]["interface"]["recall"], 0.0)
                self.assertEqual(cell["unverified_cells"], 0)


class NoiseFloorAndLoadGateTests(unittest.TestCase):
    def test_bootstrap_median_ci_is_deterministic_and_bounded(self):
        vals = [10.0, 12.0, 14.0, 16.0, 18.0]
        ci1 = bootstrap_median_ci(vals, resamples=500, seed=42)
        ci2 = bootstrap_median_ci(vals, resamples=500, seed=42)
        self.assertEqual(ci1, ci2)
        self.assertLessEqual(ci1[0], 14.0)
        self.assertGreaterEqual(ci1[1], 14.0)
        self.assertIsNone(bootstrap_median_ci([]))
        self.assertEqual(bootstrap_median_ci([7.5]), [7.5, 7.5])

    def test_noise_floor_flags_sub_floor_differences_as_indistinguishable(self):
        aa_a = [100.0, 102.0, 98.0, 101.0, 99.0, 103.0]
        aa_b = [99.0, 103.0, 101.0, 98.0, 102.0, 100.0]
        nf = compute_noise_floor((aa_a, aa_b), resamples=500, seed=7)
        self.assertEqual(nf["status"], "calibrated")
        self.assertGreater(nf["mde_ms"], 0.0)

        # Tiny 0.5 ms shift is inside the A/A noise floor -> indistinguishable.
        tiny = classify_latency_difference(
            [100.0, 100.0, 100.0, 100.0],
            [99.5, 99.5, 99.5, 99.5],
            nf,
            resamples=500,
            seed=7,
        )
        self.assertEqual(tiny["verdict"], "indistinguishable")
        self.assertEqual(tiny["reason"], "within_noise_floor")

        # Clear 30 ms speedup exceeds both CI and noise floor -> faster.
        clear = classify_latency_difference(
            [100.0, 101.0, 99.0, 100.5],
            [70.0, 71.0, 69.0, 70.5],
            nf,
            resamples=500,
            seed=7,
        )
        self.assertEqual(clear["verdict"], "faster")

        # Failed host-load gate always rejects speedup claims -> unverified.
        gated = classify_latency_difference(
            [100.0, 101.0], [50.0, 51.0], nf, load_gate_passed=False
        )
        self.assertEqual(gated["verdict"], "unverified")
        self.assertEqual(gated["reason"], "load_gate_failed")

    def test_host_load_gate_accepts_quiet_and_rejects_loaded_hosts(self):
        ok, load1 = check_host_load(4.0, load_fn=lambda: (1.25, 1.0, 0.8))
        self.assertTrue(ok)
        self.assertEqual(load1, 1.25)

        ok_high, load1_high = check_host_load(4.0, load_fn=lambda: (22.5, 18.0, 15.0))
        self.assertFalse(ok_high)
        self.assertEqual(load1_high, 22.5)

        with self.assertRaises(BenchError):
            check_host_load(0.0, load_fn=lambda: (0.5, 0.5, 0.5))

    def test_parse_perf_instructions(self):
        sample = "29041234567,,instructions:u,123456789,100.00,,\n"
        self.assertEqual(parse_perf_instructions(sample), 29041234567)
        self.assertIsNone(parse_perf_instructions("<not supported>,,instructions:u,0,100.00,,\n"))
        self.assertIsNone(parse_perf_instructions(""))

    def test_summarize_latency_includes_ci95_and_instructions(self):
        samples = [
            {"arm": "devmap", "scenario": "edit", "position": 0, "wall_ms": 10.0,
             "verified": True, "instructions_retired": 1000},
            {"arm": "devmap", "scenario": "edit", "position": 1, "wall_ms": 12.0,
             "verified": True, "instructions_retired": 1100},
            {"arm": "devmap", "scenario": "edit", "position": 0, "wall_ms": 14.0,
             "verified": True, "instructions_retired": 1200},
        ]
        summary = summarize_latency(samples, bootstrap_resamples=200, seed=1)
        cell = summary["devmap/edit"]
        self.assertIn("ci95_ms", cell)
        self.assertEqual(len(cell["ci95_ms"]), 2)
        self.assertEqual(cell["instructions_retired"]["median"], 1100.0)

    def test_parse_args_supports_subcommands_and_mode_flag(self):
        a1 = parse_args(["accuracy", "--config", "c.json", "--out", "o", "--manifest", "m.json"])
        a2 = parse_args(["--mode", "accuracy", "--config", "c.json", "--out", "o", "--manifest", "m.json"])
        self.assertEqual((a1.mode, a2.mode), ("accuracy", "accuracy"))
        self.assertEqual(a1.manifest, Path("m.json"))

        l1 = parse_args(["latency", "--config", "c.json", "--out", "o", "--max-load", "3.5", "--collect-instructions"])
        l2 = parse_args(["--mode", "latency", "--config", "c.json", "--out", "o", "--max-load", "3.5", "--collect-instructions"])
        self.assertEqual((l1.mode, l2.mode), ("latency", "latency"))
        self.assertEqual((l1.max_load, l2.max_load), (3.5, 3.5))
        self.assertTrue(l1.collect_instructions and l2.collect_instructions)

    def test_latency_mode_rejects_rounds_above_load_gate_end_to_end(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo = root / "src-repo"
            repo.mkdir()
            (repo / "app.py").write_text("def hello():\n    return 1\n")
            subprocess.run(["git", "init", "-q"], cwd=repo, check=True)
            subprocess.run(["git", "config", "user.email", "test@example.com"], cwd=repo, check=True)
            subprocess.run(["git", "config", "user.name", "Test"], cwd=repo, check=True)
            subprocess.run(["git", "add", "app.py"], cwd=repo, check=True)
            subprocess.run(["git", "commit", "-q", "-m", "init"], cwd=repo, check=True)
            commit = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=repo, text=True).strip()

            stub = root / "stub_devmap.py"
            stub.write_text(
                "#!/usr/bin/env python3\n"
                "import json, pathlib, sys\n"
                "args = sys.argv[1:]\n"
                "if '--version' in args:\n"
                "    print('stub-devmap 0.1.0')\n"
                "elif 'paths' in args:\n"
                "    r = args[-1]\n"
                "    print(json.dumps({'root': r, 'db_path': str(pathlib.Path(r).parent / 'devmap.sqlite')}))\n"
                "elif 'build' in args:\n"
                "    print(json.dumps({'ok': True}))\n"
                "elif 'search' in args:\n"
                "    q = args[args.index('search') + 1]\n"
                "    p = pathlib.Path('gt_python/m0.py')\n"
                "    items = [{'file_path': 'gt_python/m0.py', 'symbol_name': q}] if p.exists() and q in p.read_text() else []\n"
                "    print(json.dumps({'items': items, 'truncated': False, 'resolution': 'Available', 'total': len(items), 'shown': len(items), 'hidden': 0}))\n"
            )
            stub.chmod(stub.stat().st_mode | stat.S_IEXEC)

            cfg = {
                "devmap": str(stub),
                "devmap_b": str(stub),
                "repositories": [{"name": "demo", "path": str(repo), "revision": commit}],
            }
            out_loaded = root / "out-loaded"
            out_loaded.mkdir()
            args_loaded = parse_args(["--mode", "latency", "--config", "c.json", "--out", str(out_loaded),
                                      "--repeat", "2", "--aa-rounds", "2", "--max-load", "1.0"])
            latency_mode(args_loaded, cfg, out_loaded, Recorder(out_loaded), load_fn=lambda: (25.0, 20.0, 18.0))
            summary_loaded = json.loads((out_loaded / "summary.json").read_text())
            self.assertFalse(summary_loaded["load_gate"]["passed"])
            self.assertGreater(summary_loaded["load_gate"]["rounds_rejected"], 0)
            self.assertEqual(summary_loaded["comparisons"]["devmap_b_vs_devmap/edit"]["verdict"], "unverified")

            out_quiet = root / "out-quiet"
            out_quiet.mkdir()
            args_quiet = parse_args(["--mode", "latency", "--config", "c.json", "--out", str(out_quiet),
                                     "--repeat", "2", "--aa-rounds", "2", "--max-load", "50.0"])
            latency_mode(args_quiet, cfg, out_quiet, Recorder(out_quiet), load_fn=lambda: (0.5, 0.4, 0.3))
            summary_quiet = json.loads((out_quiet / "summary.json").read_text())
            self.assertTrue(summary_quiet["load_gate"]["passed"])
            self.assertEqual(summary_quiet["load_gate"]["rounds_rejected"], 0)
            self.assertEqual(summary_quiet["noise_floor"]["status"], "calibrated")
            self.assertIn("ci95_ms", summary_quiet["cells"]["devmap/edit"])


class PeerRegistryAndCapabilitiesTests(unittest.TestCase):
    EXPECTED_PEERS = (
        "devmap", "codegraph", "cbm", "gitnexus", "graphify",
        "gortex", "serena", "aider", "scip", "codeql", "semgrep",
    )

    def test_peer_registry_registers_devmap_and_all_ten_local_peers(self):
        import competition_bench as cb
        self.assertTrue(hasattr(cb, "PEER_REGISTRY"), "PEER_REGISTRY missing from competition_bench")
        registry = cb.PEER_REGISTRY
        self.assertEqual(set(registry.keys()), set(self.EXPECTED_PEERS))
        for name, spec in registry.items():
            caps = spec.capabilities
            for flag in ("cli_search", "cli_callers", "mcp_server", "incremental_edit", "daemon_mode"):
                self.assertIsInstance(getattr(caps, flag), bool, f"{name}.{flag} must be bool")

    def test_capability_gating_on_adapter(self):
        import competition_bench as cb
        with tempfile.TemporaryDirectory() as tmp:
            root, state = Path(tmp) / "repo", Path(tmp) / "state"
            root.mkdir()
            state.mkdir()
            # CLI-only peers do not expose persistent MCP server
            for cli_only in ("aider", "scip", "codeql", "semgrep"):
                adapter = cb.Adapter(cli_only, f"/usr/bin/{cli_only}", root, state, "proj")
                self.assertFalse(cb.PEER_REGISTRY[cli_only].capabilities.mcp_server)
                self.assertIsNone(adapter.server())
                self.assertIsNone(adapter.callers_call("target"))
            # Native MCP peers expose stdio MCP servers and tool calls
            for mcp_peer in ("devmap", "codegraph", "cbm", "gitnexus", "graphify", "gortex", "serena"):
                adapter = cb.Adapter(mcp_peer, f"/usr/bin/{mcp_peer}", root, state, "proj")
                self.assertTrue(cb.PEER_REGISTRY[mcp_peer].capabilities.mcp_server, mcp_peer)
                self.assertIsNotNone(adapter.server(), mcp_peer)
                self.assertIsNotNone(adapter.search_call("target"), mcp_peer)
                self.assertIsNotNone(adapter.callers_call("target"), mcp_peer)
            # Search-only peers do not expose CLI callers
            for no_callers in ("aider", "semgrep"):
                adapter = cb.Adapter(no_callers, f"/usr/bin/{no_callers}", root, state, "proj")
                self.assertFalse(cb.PEER_REGISTRY[no_callers].capabilities.cli_callers)
                self.assertIsNone(adapter.callers("target"))
            # Serena is MCP-only
            serena = cb.Adapter("serena", "/usr/bin/serena", root, state, "proj")
            self.assertTrue(cb.PEER_REGISTRY["serena"].capabilities.mcp_server)
            self.assertFalse(cb.PEER_REGISTRY["serena"].capabilities.cli_callers)
            self.assertIsNotNone(serena.server())
            self.assertIsNotNone(serena.callers_call("target"))
            self.assertIsNone(serena.callers("target"))
            # Gortex declares daemon mode
            self.assertTrue(cb.PEER_REGISTRY["gortex"].capabilities.daemon_mode)

    def test_bench_env_isolates_peer_state_directories(self):
        import competition_bench as cb
        with tempfile.TemporaryDirectory() as tmp:
            state = Path(tmp) / "arm-state"
            env = cb.bench_env(state)
            self.assertEqual(env["GITNEXUS_HOME"], str(state / "gitnexus-home"))
            self.assertEqual(env["SEMGREP_SEND_METRICS"], "off")
            self.assertEqual(env["SEMGREP_VERSION_CACHE_PATH"], str(state / "semgrep" / "version"))
            self.assertEqual(env["GORTEX_HOME"], str(state / "gortex"))
            self.assertEqual(env["SERENA_HOME"], str(state / "serena"))
            self.assertEqual(env["AIDER_CACHE_DIR"], str(state / "aider"))
            self.assertEqual(env["CODEQL_HOME"], str(state / "codeql"))
            self.assertEqual(env["SCIP_CACHE_DIR"], str(state / "scip"))
            self.assertEqual(env["GRAPHIFY_HOME"], str(state / "graphify"))
            self.assertEqual(env["CBM_CACHE_DIR"], str(state / "cbm"))
            self.assertEqual(env["XDG_CACHE_HOME"], str(state / "cache"))


class NewPeerProjectionTests(unittest.TestCase):
    NEW_PEERS = ("gitnexus", "graphify", "gortex", "serena", "aider", "scip", "codeql", "semgrep")

    def test_strict_schema_refusal_for_all_new_peers(self):
        for tool in self.NEW_PEERS:
            with self.subTest(tool=tool, kind="search"), self.assertRaises(BenchError):
                search_projection(tool, {"error": "malformed"})
            with self.subTest(tool=tool, kind="callers"), self.assertRaises(BenchError):
                callers_projection(tool, "target", {"error": "malformed"})

    def test_new_peer_valid_search_and_caller_projections(self):
        # gitnexus
        rows, inc = search_projection("gitnexus", {"status": "found", "symbol": {"filePath": "a.py", "name": "fn"}})
        self.assertEqual((rows, inc), ({("a.py", "fn")}, False))
        self.assertEqual(search_projection("gitnexus", {"status": "not_found"}), (set(), False))
        crows, cinc, _ = callers_projection("gitnexus", "fn", {"incoming": {"calls": [{"filePath": "b.py", "name": "caller"}]}})
        self.assertEqual((crows, cinc), ({("b.py", "caller")}, False))

        # graphify (native text + JSON)
        g_search = {"native_text": "Node: fn()\n  Source: a.py L10\n"}
        self.assertEqual(search_projection("graphify", g_search), ({("a.py", "fn")}, False))
        g_callers = {"native_text": "Affected nodes for fn()\n- caller() [calls] b.py:L20\n"}
        self.assertEqual(callers_projection("graphify", "fn", g_callers)[:2], ({("b.py", "caller")}, False))

        # gortex
        self.assertEqual(
            search_projection("gortex", {"results": [{"file_path": "a.py", "name": "fn"}], "truncated": False}),
            ({("a.py", "fn")}, False),
        )
        self.assertEqual(
            callers_projection("gortex", "fn", {"edges": [{"kind": "calls", "from": "b.py::caller", "to": "a.py::fn"}]})[:2],
            ({("b.py", "caller")}, False),
        )

        # serena
        self.assertEqual(
            search_projection("serena", {"symbols": [{"relative_path": "a.py", "name": "fn"}], "truncated": False}),
            ({("a.py", "fn")}, False),
        )
        self.assertEqual(
            callers_projection("serena", "fn", {"references": [{"relative_path": "b.py", "caller_symbol": "caller"}], "truncated": False})[:2],
            ({("b.py", "caller")}, False),
        )

        # aider
        self.assertEqual(
            search_projection("aider", {"tags": [{"rel_fname": "a.py", "name": "fn", "kind": "def"}], "truncated": False}),
            ({("a.py", "fn")}, False),
        )

        # scip
        self.assertEqual(
            search_projection("scip", {"definitions": [["a.py", "fn", 1]], "truncated": False}),
            ({("a.py", "fn")}, False),
        )
        self.assertEqual(
            callers_projection("scip", "fn", {"callers": [{"file": "b.py", "symbol": "caller"}], "truncated": False})[:2],
            ({("b.py", "caller")}, False),
        )

        # codeql
        self.assertEqual(
            search_projection("codeql", {"#select": {"tuples": [["a.py", "fn"]]}}),
            ({("a.py", "fn")}, False),
        )
        self.assertEqual(
            callers_projection("codeql", "fn", {"#select": {"tuples": [["b.py", "caller"]]}})[:2],
            ({("b.py", "caller")}, False),
        )

        # semgrep
        self.assertEqual(
            search_projection("semgrep", {"results": [{"path": "a.py", "extra": {"metavars": {"$NAME": {"abstract_content": "fn"}}}}], "errors": []}),
            ({("a.py", "fn")}, False),
        )
        found = {"path": "a.ts", "extra": {"message": "function fn(...) { ... }"}}
        # A file it could only partly parse is a warning beside a real answer; a bad pattern is not.
        warning = {"level": "warn", "type": ["PartialParsing", []]}
        self.assertEqual(search_projection("semgrep", {"results": [found], "errors": [warning]}), ({("a.ts", "fn")}, False))
        with self.assertRaisesRegex(BenchError, "Semgrep reported errors"):
            search_projection("semgrep", {"results": [], "errors": [{"level": "error", "type": "Rule parse error"}]})


class ScipPinnedDigestTests(unittest.TestCase):
    def test_pinned_indexers_fail_closed_by_default(self):
        self.assertTrue(hasattr(scip_oracle, "resolve_pinned_sha256"))
        for lang, spec in scip_oracle.PINNED_INDEXERS.items():
            with self.subTest(language=lang):
                self.assertIsNone(spec.get("sha256"))
                self.assertEqual(spec.get("sha256_by_platform"), {})
                with self.assertRaisesRegex(BenchError, "missing or invalid pinned SHA-256"):
                    scip_oracle.resolve_pinned_sha256(lang)

    def test_generate_repo_oracle_refuses_unset_sha256(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            binary = root / "fake_scip_python"
            binary.write_bytes(b"#!/bin/sh\nexit 0\n")
            binary.chmod(binary.stat().st_mode | stat.S_IEXEC)
            with self.assertRaisesRegex(BenchError, "missing or invalid pinned SHA-256"):
                scip_oracle.generate_repo_oracle(
                    {"name": "demo", "language": "python", "path": str(root), "commit": "a" * 40},
                    {"binary": str(binary)},
                    root / "work",
                    root / "out.json",
                )

    def test_resolve_pinned_sha256_accepts_explicit_and_platform_digests(self):
        explicit = hashlib.sha256(b"custom-indexer-binary").hexdigest()
        self.assertEqual(
            scip_oracle.resolve_pinned_sha256("python", {"sha256": explicit.upper()}),
            explicit,
        )
        with self.assertRaisesRegex(BenchError, "missing or invalid pinned SHA-256"):
            scip_oracle.resolve_pinned_sha256("python", {"sha256": "not-a-digest"})
        plat_digest = hashlib.sha256(b"linux-indexer-binary").hexdigest()
        with patch.dict(
            scip_oracle.PINNED_INDEXERS["python"],
            {"sha256_by_platform": {"linux-x86_64": plat_digest}},
        ):
            self.assertEqual(
                scip_oracle.resolve_pinned_sha256("python", platform_key="linux-x86_64"),
                plat_digest,
            )


class MultiPeerEndToEndTests(unittest.TestCase):
    def _make_repo(self, root: Path) -> tuple[Path, str]:
        repo = root / "repo"
        repo.mkdir()
        (repo / "a.py").write_text("def c1():\n    return direct_fn()\n")
        (repo / "b.py").write_text("def direct_fn():\n    return 1\n")
        subprocess.run(["git", "init", "-q"], cwd=repo, check=True)
        subprocess.run(["git", "config", "user.email", "test@example.com"], cwd=repo, check=True)
        subprocess.run(["git", "config", "user.name", "Test"], cwd=repo, check=True)
        subprocess.run(["git", "add", "a.py", "b.py"], cwd=repo, check=True)
        subprocess.run(["git", "commit", "-q", "-m", "init"], cwd=repo, check=True)
        commit = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=repo, text=True).strip()
        return repo, commit

    def test_accuracy_mode_handles_cli_only_mcp_only_and_search_only_peers(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo, commit = self._make_repo(root)
            manifest_path = root / "truth.json"
            manifest_path.write_text(json.dumps({
                "schema": scip_oracle.SCHEMA_VERSION, "indexer": {"name": "fixture", "sha256": "0" * 64},
                "edges": [
                    {"caller": {"file": "a.py", "symbol": "c1", "line": 1},
                     "callee": {"file": "b.py", "symbol": "direct_fn", "line": 1},
                     "stratum": "direct", "language": "python"},
                ],
            }))

            stub_scip = root / "stub_scip_python.py"
            stub_scip.write_text(
                "#!/usr/bin/env python3\n"
                "import json, pathlib, sys\n"
                "args = sys.argv[1:]\n"
                "if '--version' in args:\n"
                "    print('scip-python 0.6.48')\n"
                "elif args[:2] == ['index', '.'] and '--output' in args:\n"
                "    out_path = pathlib.Path(args[args.index('--output') + 1])\n"
                "    doc = {\n"
                "        'language': 'python',\n"
                "        'relative_path': 'a.py',\n"
                "        'symbols': [\n"
                "            {'symbol': 'scip-python python demo 0.1 `a`/c1().', 'kind': 17, 'display_name': 'c1'},\n"
                "            {'symbol': 'scip-python python demo 0.1 `b`/direct_fn().', 'kind': 17, 'display_name': 'direct_fn'},\n"
                "        ],\n"
                "        'occurrences': [\n"
                "            {'range': [0, 4, 6], 'enclosing_range': [0, 0, 2, 0], 'symbol': 'scip-python python demo 0.1 `a`/c1().', 'symbol_roles': 1},\n"
                "            {'range': [1, 11, 20], 'symbol': 'scip-python python demo 0.1 `b`/direct_fn().', 'symbol_roles': 0},\n"
                "        ],\n"
                "    }\n"
                "    doc_b = {\n"
                "        'language': 'python',\n"
                "        'relative_path': 'b.py',\n"
                "        'symbols': [\n"
                "            {'symbol': 'scip-python python demo 0.1 `b`/direct_fn().', 'kind': 17, 'display_name': 'direct_fn'},\n"
                "        ],\n"
                "        'occurrences': [\n"
                "            {'range': [0, 4, 13], 'enclosing_range': [0, 0, 2, 0], 'symbol': 'scip-python python demo 0.1 `b`/direct_fn().', 'symbol_roles': 1},\n"
                "        ],\n"
                "    }\n"
                "    out_path.write_text(json.dumps({'documents': [doc, doc_b]}))\n"
                "else:\n"
                "    sys.exit(2)\n"
            )
            stub_scip.chmod(stub_scip.stat().st_mode | stat.S_IEXEC)

            stub_serena = root / "stub_serena.py"
            stub_serena.write_text(
                "#!/usr/bin/env python3\n"
                "import json, sys\n"
                "args = sys.argv[1:]\n"
                "if '--version' in args:\n"
                "    print('stub-serena 2.1.0')\n"
                "elif args[:2] == ['project', 'index']:\n"
                "    print(json.dumps({'ok': True}))\n"
                "elif args and args[0] == 'start-mcp-server':\n"
                "    for line in sys.stdin:\n"
                "        req = json.loads(line)\n"
                "        if 'id' not in req:\n"
                "            continue\n"
                "        m = req['method']\n"
                "        if m == 'initialize':\n"
                "            res = {'protocolVersion': '2025-11-25', 'capabilities': {}}\n"
                "        elif m == 'tools/list':\n"
                "            res = {'tools': [{'name': 'find_symbol'}, {'name': 'find_referencing_symbols'}]}\n"
                "        elif m == 'tools/call':\n"
                "            if req['params']['name'] == 'find_symbol':\n"
                "                res = {'structuredContent': {'result': json.dumps([{'name_path': req['params']['arguments']['name_path_pattern'], 'relative_path': 'b.py'}])}}\n"
                "            else:\n"
                "                res = {'structuredContent': {'result': json.dumps({'a.py': {'Function': [{'name_path': 'c1'}]}})}}\n"
                "        else:\n"
                "            res = {}\n"
                "        print(json.dumps({'jsonrpc': '2.0', 'id': req['id'], 'result': res}), flush=True)\n"
                "else:\n"
                "    sys.exit(2)\n"
            )
            stub_serena.chmod(stub_serena.stat().st_mode | stat.S_IEXEC)

            stub_aider = root / "stub_aider.py"
            stub_aider.write_text("#!/usr/bin/env python3\nprint('stub-aider 0.1.0')\n")
            stub_aider.chmod(stub_aider.stat().st_mode | stat.S_IEXEC)

            out_dir = root / "out"
            out_dir.mkdir()
            cfg = {
                "scip": str(stub_scip),
                "serena": str(stub_serena),
                "aider": str(stub_aider),
                "repositories": [{"name": "demo", "path": str(repo), "revision": commit}],
            }
            args = parse_args(["accuracy", "--config", "c.json", "--out", str(out_dir), "--manifest", str(manifest_path)])
            accuracy_mode(args, cfg, out_dir, Recorder(out_dir))
            summary = json.loads((out_dir / "summary.json").read_text())
            self.assertEqual(summary["mode"], "accuracy")
            self.assertIn("devmap", summary["skipped_tools"])
            # scip: CLI measured, MCP not_supported
            self.assertEqual(summary["cells"]["demo/scip/cli"]["status"], "measured")
            self.assertEqual(summary["cells"]["demo/scip/cli"]["by_stratum"]["direct"]["recall"], 1.0)
            self.assertEqual(summary["cells"]["demo/scip/mcp"]["status"], "not_supported")
            self.assertEqual(summary["cells"]["demo/scip/mcp"]["unverified_cells"], 0)
            # serena: CLI not_supported, MCP measured
            self.assertEqual(summary["cells"]["demo/serena/cli"]["status"], "not_supported")
            self.assertEqual(summary["cells"]["demo/serena/mcp"]["status"], "measured")
            self.assertEqual(summary["cells"]["demo/serena/mcp"]["by_stratum"]["direct"]["recall"], 1.0)
            # aider: both not_supported, zero unverified_cells
            self.assertEqual(summary["cells"]["demo/aider/cli"]["status"], "not_supported")
            self.assertEqual(summary["cells"]["demo/aider/mcp"]["status"], "not_supported")
            self.assertEqual(summary["cells"]["demo/aider/cli"]["unverified_cells"], 0)

    def test_latency_mode_counterbalances_edit_capable_peers_and_skips_non_edit_peers(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo, commit = self._make_repo(root)

            stub_devmap = root / "stub_devmap.py"
            stub_devmap.write_text(
                "#!/usr/bin/env python3\n"
                "import json, pathlib, sys\n"
                "args = sys.argv[1:]\n"
                "if '--version' in args:\n"
                "    print('stub-devmap 0.1.0')\n"
                "elif 'paths' in args:\n"
                "    r = args[-1]\n"
                "    print(json.dumps({'root': r, 'db_path': str(pathlib.Path(r).parent / 'devmap.sqlite')}))\n"
                "elif 'build' in args:\n"
                "    print(json.dumps({'ok': True}))\n"
                "elif 'search' in args:\n"
                "    q = args[args.index('search') + 1]\n"
                "    p = pathlib.Path('gt_python/m0.py')\n"
                "    items = [{'file_path': 'gt_python/m0.py', 'symbol_name': q}] if p.exists() and q in p.read_text() else []\n"
                "    print(json.dumps({'items': items, 'truncated': False, 'resolution': 'Available', 'total': len(items), 'shown': len(items), 'hidden': 0}))\n"
            )
            stub_devmap.chmod(stub_devmap.stat().st_mode | stat.S_IEXEC)

            stub_gitnexus = root / "stub_gitnexus.py"
            stub_gitnexus.write_text(
                "#!/usr/bin/env python3\n"
                "import json, pathlib, sys\n"
                "args = sys.argv[1:]\n"
                "if '--version' in args:\n"
                "    print('stub-gitnexus 1.6.9')\n"
                "elif 'analyze' in args:\n"
                "    print(json.dumps({'ok': True}))\n"
                "elif 'context' in args:\n"
                "    q = args[args.index('context') + 1]\n"
                "    p = pathlib.Path('gt_python/m0.py')\n"
                "    if p.exists() and q in p.read_text():\n"
                "        print(json.dumps({'status': 'found', 'symbol': {'filePath': 'gt_python/m0.py', 'name': q}}))\n"
                "    else:\n"
                "        print(json.dumps({'status': 'not_found'}))\n"
            )
            stub_gitnexus.chmod(stub_gitnexus.stat().st_mode | stat.S_IEXEC)

            stub_aider = root / "stub_aider.py"
            stub_aider.write_text("#!/usr/bin/env python3\nprint('stub-aider 0.1.0')\n")
            stub_aider.chmod(stub_aider.stat().st_mode | stat.S_IEXEC)

            out_dir = root / "out-lat"
            out_dir.mkdir()
            cfg = {
                "devmap": str(stub_devmap),
                "gitnexus": str(stub_gitnexus),
                "aider": str(stub_aider),
                "repositories": [{"name": "demo", "path": str(repo), "revision": commit}],
            }
            args = parse_args(["--mode", "latency", "--config", "c.json", "--out", str(out_dir),
                               "--repeat", "2", "--aa-rounds", "2", "--max-load", "50.0"])
            latency_mode(args, cfg, out_dir, Recorder(out_dir), load_fn=lambda: (0.4, 0.3, 0.2))
            summary = json.loads((out_dir / "summary.json").read_text())
            report = json.loads((out_dir / "latency.json").read_text())
            self.assertTrue(summary["load_gate"]["passed"])
            self.assertEqual(summary["noise_floor"]["status"], "calibrated")
            self.assertEqual(report["arms"], ["devmap", "gitnexus"])
            self.assertIn("aider", report["not_supported_arms"])
            self.assertIn("gitnexus_vs_devmap/edit", summary["comparisons"])


class LocalPeersAdapterAndProjectionTests(unittest.TestCase):
    def test_tools_and_arms_include_local_peers(self):
        for tool in ("devmap", "codegraph", "cbm", "gitnexus", "graphify", "gortex"):
            self.assertIn(tool, TOOLS)
        arm_keys = {key for key, _ in ARMS}
        for key in ("devmap", "devmap_b", "codegraph", "cbm", "gitnexus", "graphify", "gortex"):
            self.assertIn(key, arm_keys)

    def test_bench_env_isolates_gitnexus_home(self):
        with tempfile.TemporaryDirectory() as tmp:
            state = Path(tmp)
            env = bench_env(state)
            self.assertEqual(env["GITNEXUS_HOME"], str(state / "gitnexus-home"))

    def test_adapter_cli_commands_and_mcp_servers_for_local_peers(self):
        root = Path("/tmp/fake-repo")
        state = Path("/tmp/fake-state")

        gn = Adapter("gitnexus", "/usr/bin/gitnexus", root, state, "proj")
        self.assertEqual(gn.build(True), ["/usr/bin/gitnexus", "analyze", str(root), "--index-only", "--name", "proj"])
        self.assertEqual(gn.search("foo"), ["/usr/bin/gitnexus", "context", "foo", "-r", str(root), "-l", "100", "--content"])
        self.assertEqual(gn.callers("foo"), ["/usr/bin/gitnexus", "context", "foo", "-r", str(root), "-l", "1000", "--content"])
        self.assertEqual(gn.server(), ["/usr/bin/gitnexus", "mcp"])
        self.assertEqual(gn.search_call("foo")[0], "context")
        self.assertEqual(gn.callers_call("foo")[0], "context")

        gr = Adapter("graphify", "/usr/bin/graphify", root, state, "proj")
        self.assertEqual(gr.build(True), ["/usr/bin/graphify", "extract", str(root), "--code-only", "--no-cluster"])
        graph_path = str(root / "graphify-out" / "graph.json")
        self.assertEqual(gr.search("foo"), ["/usr/bin/graphify", "explain", "foo", "--graph", graph_path])
        self.assertEqual(gr.callers("foo"), ["/usr/bin/graphify", "affected", "foo", "--relation", "calls", "--depth", "1", "--graph", graph_path])
        self.assertEqual(gr.server(), ["/usr/bin/graphify-mcp", graph_path])
        self.assertEqual(gr.search_call("foo")[0], "get_node")
        self.assertEqual(gr.callers_call("foo")[0], "get_neighbors")

        gx = Adapter("gortex", "/usr/bin/gortex", root, state, "proj")
        self.assertEqual(gx.build(True), ["/usr/bin/gortex", "track", str(root), "--name", "proj", "--wait"])
        self.assertEqual(gx.build(), ["/usr/bin/gortex", "call", "reindex_repository", "--arg", f"path={root}", "--index", str(root)])
        self.assertEqual(gx.search("foo"), ["/usr/bin/gortex", "query", "symbol", "foo", "--index", str(root), "--format", "json", "--limit", "100"])
        self.assertEqual(gx.callers("foo"), ["/usr/bin/gortex", "query", "callers", "foo", "--index", str(root), "--format", "json", "--depth", "1", "--limit", "1000"])
        self.assertEqual(gx.server()[-2:], ["/usr/bin/gortex", "mcp"])
        self.assertEqual(gx.search_call("foo"), ("search", {"operation": "symbols", "query": "foo", "options": {"limit": 100}}))
        self.assertEqual(gx.callers_call("foo")[0], "relations")

    def test_gitnexus_search_and_callers_projections_and_refusals(self):
        found = {
            "status": "found",
            "symbol": {"name": "leaf", "filePath": "src/b.py"},
            "incoming": {"calls": [{"name": "caller_a", "filePath": "src/a.py"}]},
        }
        self.assertEqual(search_projection("gitnexus", found), ({("src/b.py", "leaf")}, False))
        rows, incomplete, _ = callers_projection("gitnexus", "leaf", found)
        self.assertEqual(rows, {("src/a.py", "caller_a")})
        self.assertFalse(incomplete)

        # "Not found" answers a search, but says nothing about who the callers are.
        not_found = {"error": "Symbol 'missing_fn' not found"}
        self.assertEqual(search_projection("gitnexus", not_found), (set(), False))
        for tool, native in (("gitnexus", not_found), ("graphify", {"native_text": "No node found for missing_fn"})):
            with self.subTest(tool=tool), self.assertRaises(BenchError):
                callers_projection(tool, "missing_fn", native)
        full = {"status": "found", "incoming": {"calls": [{"name": "c", "filePath": "a.py"}], "uses": [{}] * 29}}
        self.assertTrue(callers_projection("gitnexus", "leaf", full)[1])

        # Generic/malformed errors MUST be refused.
        for bad in ({"error": "unavailable"}, {"status": "found", "symbol": {}}, {"status": "unknown"}):
            with self.subTest(bad=bad), self.assertRaises(BenchError):
                search_projection("gitnexus", bad)
        for bad in ({"error": "corrupt"}, {"status": "found", "symbol": {"name": "x", "filePath": "a.py"}},
                    {"status": "found", "incoming": {"calls": [{"name": "c"}]}}):
            with self.subTest(bad=bad), self.assertRaises(BenchError):
                callers_projection("gitnexus", "leaf", bad)

    def test_graphify_search_and_callers_projections_and_refusals(self):
        found_text = {"native_text": "Node: leaf()\n  Source: src/b.py L12\n  Kind: function\n"}
        self.assertEqual(search_projection("graphify", found_text), ({("src/b.py", "leaf")}, False))
        self.assertEqual(search_projection("graphify", {"native_text": "Node 'missing' not found"}), (set(), False))

        affected_text = {"native_text": (
            "Affected nodes for leaf() (depth 1):\n"
            "- caller_a() [calls] src/a.py:L10\n"
            "- helper() [imports] src/h.py:L2\n"
        )}
        rows, incomplete, aside = callers_projection("graphify", "leaf", affected_text)
        self.assertEqual(rows, {("src/a.py", "caller_a")})
        self.assertFalse(incomplete)
        self.assertEqual(aside, {"non_call_edges": 1})

        for bad in ({"error": "unavailable"}, {"native_text": "unexpected prose"}, {"native_text": "Node: leaf()\n"}):
            with self.subTest(bad=bad), self.assertRaises(BenchError):
                search_projection("graphify", bad)
        for bad in ({"error": "unavailable"}, {"native_text": "Affected nodes for other()\n"},
                    {"native_text": "Affected nodes for leaf():\n- malformed line\n"}):
            with self.subTest(bad=bad), self.assertRaises(BenchError):
                callers_projection("graphify", "leaf", bad)

    def test_a_call_at_module_level_is_set_aside_for_every_tool(self):
        # The same fact from six tools. Charging it to some of them as a wrong answer
        # gave DevMap a precision its peers could not reach.
        answers = {
            "devmap": {"resolution": "Available", "truncated": False, "items": [
                {"edge_kind": "Calls", "target_symbol": "src/b.py::leaf", "source_symbol": "tests/t.py", "source_file": "tests/t.py"}]},
            "codegraph": {"callers": [{"filePath": "tests/t.py", "name": "t.py", "kind": "file"}]},
            "gortex": {"repo_prefix": "demo", "edges": [
                {"kind": "calls", "from": "demo/tests/t.py", "to": "demo/src/b.py::leaf"}]},
            "gitnexus": {"status": "found", "incoming": {"calls": [
                {"uid": "File:tests/t.py", "name": "t.py", "filePath": "tests/t.py"}]}},
            "cbm": {"callers": {"cols": ["name", "hop"], "groups": [{"qn_prefix": "demo.tests", "rows": [["t", 1]]}]}},
            "graphify": {"native_text": "Affected nodes for leaf()\n- t.py [calls] tests/t.py:L3"},
            "serena": {"tests/t.py": {"File": [{"name_path": "t"}], "Variable": [{"name_path": "TOP"}]}},
        }
        for tool, native in answers.items():
            with self.subTest(tool=tool):
                rows, _incomplete, aside = callers_projection(tool, "leaf", native, files=["tests/t.py", "tests/__init__.py"])
                self.assertEqual(rows, set())
                self.assertGreaterEqual(sum(aside.values()), 1)

    def test_a_tool_that_reports_recursion_loses_nothing(self):
        manifest = {"edges": [{"stratum": "direct", "caller": {"file": "a.py", "symbol": "use"},
                               "callee": {"file": "a.py", "symbol": "leaf"}}]}
        score = score_stratified_callers(manifest, {"leaf": {
            "status": "measured", "returned": {("a.py", "use"), ("a.py", "leaf")}}})
        self.assertEqual((score["precision"], score["recall"]), (1.0, 1.0))
        self.assertEqual(score["by_stratum"]["direct"]["precision"], 1.0)

    def test_cbm_go_rows_name_the_package_not_the_file(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "core").mkdir()
            (root / "core/enc.go").write_text("package core\nfunc (e *jsonEncoder) Clone() {}\nfunc (o *other) Free() {}\n")
            (root / "core/other.go").write_text("package core\nfunc (o other) Clone() {}\nfunc build[T any]() {}\n")
            (root / "main_test.go").write_text("package main\nfunc TestMain(t *testing.T) {}\n")
            native = {"callers": {"cols": ["name", "hop"], "groups": [
                {"qn_prefix": "p.core.jsonEncoder", "rows": [["Clone", 1]]},
                {"qn_prefix": "p.core", "rows": [["build", 1]]},
                {"qn_prefix": "p", "rows": [["TestMain", 1]]}]}}
            files = ["core/enc.go", "core/other.go", "main_test.go"]
            rows, _incomplete, _aside = callers_projection("cbm", "leaf", native, files=files, root=root)
            self.assertEqual(rows, {("core/enc.go", "Clone"), ("core/other.go", "build"), ("main_test.go", "TestMain")})
            native["callers"]["groups"] = [{"qn_prefix": "p.core", "rows": [["Clone", 1]]}]
            with self.assertRaises(BenchError):
                callers_projection("cbm", "leaf", native, files=files, root=root)

    def test_ambiguous_answer_is_asked_again_with_the_definition(self):
        def ctx(tool):
            return PeerContext(binary=tool, root=Path("/r"), state=Path("/s"), project="p", def_file="src/a.rs")
        candidates = {"ambiguous": True, "candidates": [
            {"file_path": "p/Cargo.toml", "id": "p/Cargo.toml::bstr", "kind": "variable", "name": "bstr"},
            {"file_path": "p/other/src/a.rs", "id": "p/other/src/a.rs::X.bstr", "kind": "method", "name": "bstr"},
            {"file_path": "p/src/a.rs", "id": "p/src/a.rs::T.bstr", "kind": "method", "name": "bstr"}]}
        gortex = get_plugin("gortex")
        self.assertEqual(gortex.callers_requalified(ctx("gortex"), "bstr", candidates), "p/src/a.rs::T.bstr")
        candidates["candidates"].append({**candidates["candidates"][-1], "id": "p/src/a.rs::U.bstr"})
        self.assertIsNone(gortex.callers_requalified(ctx("gortex"), "bstr", candidates))
        self.assertIsNone(gortex.callers_requalified(ctx("gortex"), "bstr", {"edges": [], "nodes": []}))
        graphify = get_plugin("graphify")
        self.assertEqual(graphify.callers_requalified(ctx("graphify"), "bstr", {"native_text": "Ambiguous: 'bstr' matches"}),
                         "src/a.rs::bstr")
        two = {"native_text": "Ambiguous: 'src/a.rs::bstr' matches 2 nodes in src/a.rs.\n  L3\n    id: a_bstr\n"
                              "  L9\n    id: a_bstr_68\nRetry with the full node id."}
        lined = PeerContext(binary="g", root=Path("/r"), state=Path("/s"), project="p", def_file="src/a.rs", def_line=9)
        self.assertEqual(graphify.callers_requalified(lined, "bstr", two), "a_bstr_68")
        self.assertIsNone(get_plugin("devmap").callers_requalified(ctx("devmap"), "bstr", candidates))

    def test_graphify_ambiguity_on_stderr_is_an_answer(self):
        with tempfile.TemporaryDirectory() as directory:
            out = Path(directory)
            recorder = Recorder.__new__(Recorder)
            recorder.out = out
            (out / "o").write_text("")
            (out / "e").write_text("Ambiguous: 'b' matches 2 nodes in a.py.\n")
            record = {"ok": False, "stdout": "o", "stderr": "e", "label": "x"}
            self.assertIn("Ambiguous", recorder.read_output(record, "graphify")["native_text"])
            with self.assertRaises(BenchError):
                recorder.read_output(record, "gortex")

    def test_requalified_answer_replaces_the_unreadable_one(self):
        class Fake:
            tool, custom_spec, root = "graphify", None, Path("/r")
            def source_files(self): return ["src/a.rs"]
            def callers_requalified(self, symbol, payload, definition): return f"{definition[0]}::{symbol}"
        asked = []
        def ask(name):
            asked.append(name)
            return {"native_text": "Ambiguous: 'b' matches 2 nodes" if name == "b"
                    else "Affected nodes for .b()\nRelations: calls\nDepth: 1\n- .c() [calls] src/a.rs:L3"}
        observed = ask_callers(Fake(), "b", ("src/a.rs", 3), ask)
        self.assertEqual((asked, observed["returned"]), (["b", "src/a.rs::b"], {("src/a.rs", "c")}))

    def test_codegraph_answer_with_several_definitions_is_read(self):
        text = ("**Callers of b — 2 distinct definitions (narrow with `file`)**\n\n**b** (import) — a.rs:3\n- (no callers)\n\n"
                "**T::b** (method) — a.rs:9\n- c (function) - a.rs:20\n")
        self.assertEqual(callers_projection("codegraph", "b", {"native_text": text})[0], {("a.rs", "c")})

    def test_serena_anonymous_callback_is_not_a_caller_name(self):
        value = {"a.ts": {"Function": [{"name_path": "outer/doc.indented() callback[0]"}, {"name_path": "outer"}]}}
        rows, _, aside = callers_projection("serena", "indented", value)
        self.assertEqual((rows, aside["non_function_rows"]), ({("a.ts", "outer")}, 0))

    def test_gortex_overloaded_callee_keeps_its_callers(self):
        value = {"nodes": [], "edges": [{"from": "a.ts::f", "to": "a.ts::g_L12", "kind": "calls"}]}
        self.assertEqual(callers_projection("gortex", "g", value)[0], {("a.ts", "f")})

    def test_gortex_mcp_server_has_a_parent_inside_the_repository(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory).resolve()
            fake = root / "gortex"
            fake.write_text(f"#!{sys.executable}\nimport os, sys\n"
                            "sys.stderr.write(os.readlink(f'/proc/{os.getppid()}/cwd') + ' ' + ' '.join(sys.argv[1:]))\n")
            fake.chmod(0o755)
            ctx = PeerContext(binary=str(fake), root=root, state=root, project="p")
            spec = get_plugin("gortex").server_command(ctx)
            done = subprocess.run(spec.argv, cwd=spec.cwd, capture_output=True, text=True, check=True)
            self.assertEqual(done.stderr, f"{root} mcp")

    def test_gortex_search_and_callers_projections_and_refusals(self):
        search_res = {
            "query_class": "symbol",
            "_truncated_by_budget": False,
            "results": [
                {"file_path": "demo-gortex/src/b.py", "name": "leaf", "repo_prefix": "demo-gortex"},
            ],
        }
        self.assertEqual(search_projection("gortex", search_res), ({("src/b.py", "leaf")}, False))
        search_res["_truncated_by_budget"] = True
        self.assertEqual(search_projection("gortex", search_res), ({("src/b.py", "leaf")}, True))

        callers_res = {
            "repo_prefix": "demo-gortex",
            "edges": [
                {"kind": "calls", "from": "demo-gortex/src/a.py::caller_a", "to": "demo-gortex/src/b.py::leaf"},
                {"kind": "imports", "from": "demo-gortex/src/c.py::mod", "to": "demo-gortex/src/b.py::leaf"},
            ],
        }
        rows, incomplete, aside = callers_projection("gortex", "leaf", callers_res)
        self.assertEqual(rows, {("src/a.py", "caller_a")})
        self.assertFalse(incomplete)
        self.assertEqual(aside, {"non_call_edges": 1})

        for bad in ({"error": "unavailable"}, {"results": [{"name": "leaf"}]}):
            with self.subTest(bad=bad), self.assertRaises(BenchError):
                search_projection("gortex", bad)
        for bad in ({"error": "unavailable"}, {"edges": [{"kind": "calls", "from": "no_sep", "to": "b.py::leaf"}]}):
            with self.subTest(bad=bad), self.assertRaises(BenchError):
                callers_projection("gortex", "leaf", bad)

    def test_custom_peers_validation_and_strict_schema_projection(self):
        cfg = {
            "custom_peers": {
                "serena": {
                    "binary": "/usr/local/bin/serena-cli",
                    "build": ["{binary}", "index", "{root}"],
                    "search": ["{binary}", "search", "{query}", "--root", "{root}"],
                    "callers": ["{binary}", "callers", "{symbol}", "--root", "{root}"],
                    "json_path": "data.matches",
                }
            }
        }
        peers = validate_custom_peers(cfg)
        self.assertIn("serena", peers)
        adapter = Adapter("serena", peers["serena"]["binary"], Path("/tmp/r"), Path("/tmp/s"), "p",
                          custom_spec=peers["serena"])
        self.assertEqual(adapter.build(True), ["/usr/local/bin/serena-cli", "index", "/tmp/r"])
        self.assertEqual(adapter.search("foo"), ["/usr/local/bin/serena-cli", "search", "foo", "--root", "/tmp/r"])
        self.assertEqual(adapter.callers("foo"), ["/usr/local/bin/serena-cli", "callers", "foo", "--root", "/tmp/r"])
        self.assertIsNone(adapter.server())

        nested = {"data": {"matches": [{"file": "src/a.py", "symbol": "caller_a"}]}, "truncated": False}
        self.assertEqual(search_projection("serena", nested, custom_spec=peers["serena"]),
                         ({("src/a.py", "caller_a")}, False))
        rows, incomplete, _ = callers_projection("serena", "leaf", nested, custom_spec=peers["serena"])
        self.assertEqual(rows, {("src/a.py", "caller_a")})
        self.assertFalse(incomplete)

        # Malformed custom peer payloads must fail closed.
        for bad in (
            {"data": {"matches": [{"file": "src/a.py"}]}},
            {"data": {"matches": [{"file": "", "symbol": "x"}]}},
            {"data": {"wrong_key": []}},
            {"error": "boom"},
        ):
            with self.subTest(bad=bad), self.assertRaises(BenchError):
                search_projection("serena", bad, custom_spec=peers["serena"])
            with self.subTest(bad=bad), self.assertRaises(BenchError):
                callers_projection("serena", "leaf", bad, custom_spec=peers["serena"])

        # Invalid custom_peers configs must be rejected.
        for bad_cfg in (
            {"custom_peers": ["not-a-dict"]},
            {"custom_peers": {"devmap": {"binary": "/bin/x", "build": ["{binary}"]}}},
            {"custom_peers": {"bad name!": {"binary": "/bin/x", "build": ["{binary}"]}}},
            {"custom_peers": {"semgrep": {"binary": "/bin/x"}}},
            {"custom_peers": {"semgrep": {"binary": "/bin/x", "build": ["{binary}", "{unknown_var}"]}}},
        ):
            with self.subTest(bad_cfg=bad_cfg), self.assertRaises(BenchError):
                validate_custom_peers(bad_cfg)

    def test_accuracy_mode_runs_cli_only_peers_and_custom_peer_and_skips_mcp(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo = root / "repo"
            repo.mkdir()
            (repo / "a.py").write_text("def c1():\n    return direct_fn()\n")
            (repo / "b.py").write_text("def direct_fn():\n    return 1\n")
            subprocess.run(["git", "init", "-q"], cwd=repo, check=True)
            subprocess.run(["git", "config", "user.email", "test@example.com"], cwd=repo, check=True)
            subprocess.run(["git", "config", "user.name", "Test"], cwd=repo, check=True)
            subprocess.run(["git", "add", "a.py", "b.py"], cwd=repo, check=True)
            subprocess.run(["git", "commit", "-q", "-m", "init"], cwd=repo, check=True)
            commit = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=repo, text=True).strip()

            manifest_data = {
                "schema": scip_oracle.SCHEMA_VERSION, "indexer": {"name": "fixture", "sha256": "0" * 64},
                "edges": [
                    {"caller": {"file": "a.py", "symbol": "c1", "line": 1},
                     "callee": {"file": "b.py", "symbol": "direct_fn", "line": 1},
                     "stratum": "direct", "language": "python"},
                ],
            }
            manifest_path = root / "truth.json"
            manifest_path.write_text(json.dumps(manifest_data))

            def make_stub(name: str, body: str) -> Path:
                p = root / f"stub_{name}.py"
                p.write_text("#!/usr/bin/env python3\n" + body)
                p.chmod(p.stat().st_mode | stat.S_IEXEC)
                return p

            gn_stub = make_stub(
                "gitnexus",
                "import json, os, sys\n"
                "args = sys.argv[1:]\n"
                "if '--version' in args: print('gitnexus 1.6.9')\n"
                "elif args[0] == 'analyze':\n"
                "    assert 'GITNEXUS_HOME' in os.environ\n"
                "    print(json.dumps({'ok': True}))\n"
                "elif args[0] == 'context':\n"
                "    sym = args[1]\n"
                "    print(json.dumps({'status': 'found', 'symbol': {'name': sym, 'filePath': 'b.py'}, "
                "'incoming': {'calls': [{'name': 'c1', 'filePath': 'a.py'}]}}))\n"
                "elif args[0] == 'mcp':\n"
                "    for line in sys.stdin:\n"
                "        req = json.loads(line)\n"
                "        if 'id' not in req: continue\n"
                "        m = req['method']\n"
                "        if m == 'initialize': res = {'protocolVersion': '2025-11-25', 'capabilities': {}}\n"
                "        elif m == 'tools/list': res = {'tools': [{'name': 'context'}, {'name': 'impact'}]}\n"
                "        elif m == 'tools/call':\n"
                "            sym = req['params']['arguments']['name']\n"
                "            res = {'structuredContent': {'status': 'found', 'symbol': {'name': sym, 'filePath': 'b.py'}, "
                "'incoming': {'calls': [{'name': 'c1', 'filePath': 'a.py'}]}}}\n"
                "        else: res = {}\n"
                "        print(json.dumps({'jsonrpc': '2.0', 'id': req['id'], 'result': res}), flush=True)\n",
            )
            gr_stub = make_stub(
                "graphify",
                "import json, sys\n"
                "args = sys.argv[1:]\n"
                "if '--version' in args: print('graphify 0.9.59')\n"
                "elif args[0] == 'extract': print('extracted')\n"
                "elif args[0] == 'affected':\n"
                "    sym = args[1]\n"
                "    print(f'Affected nodes for {sym}():\\n- c1() [calls] a.py:L1')\n"
                "else:\n"
                "    for line in sys.stdin:\n"
                "        req = json.loads(line)\n"
                "        if 'id' not in req: continue\n"
                "        m = req['method']\n"
                "        if m == 'initialize': res = {'protocolVersion': '2025-11-25', 'capabilities': {}}\n"
                "        elif m == 'tools/list': res = {'tools': [{'name': 'get_node'}, {'name': 'get_neighbors'}]}\n"
                "        elif m == 'tools/call':\n"
                "            res = {'structuredContent': {'affected': [{'file': 'a.py', 'name': 'c1', 'relation': 'calls'}], 'truncated': False}}\n"
                "        else: res = {}\n"
                "        print(json.dumps({'jsonrpc': '2.0', 'id': req['id'], 'result': res}), flush=True)\n",
            )
            shutil.copy2(gr_stub, Path(gr_stub).with_name("graphify-mcp"))
            gx_stub = make_stub(
                "gortex",
                "import json, sys\n"
                "args = sys.argv[1:]\n"
                "if '--version' in args: print('gortex 0.64.3')\n"
                "elif args[0] == 'call': print(json.dumps({'ok': True}))\n"
                "elif args[:2] == ['query', 'callers']:\n"
                "    sym = args[2]\n"
                "    print(json.dumps({'repo_prefix': 'demo-gortex', 'edges': ["
                "{'kind': 'calls', 'from': 'demo-gortex/a.py::c1', 'to': f'demo-gortex/b.py::{sym}'}]}))\n"
                "elif args[0] == 'mcp':\n"
                "    for line in sys.stdin:\n"
                "        req = json.loads(line)\n"
                "        if 'id' not in req: continue\n"
                "        m = req['method']\n"
                "        if m == 'initialize': res = {'protocolVersion': '2025-11-25', 'capabilities': {}}\n"
                "        elif m == 'tools/list': res = {'tools': [{'name': 'search'}, {'name': 'relations'}]}\n"
                "        elif m == 'tools/call':\n"
                "            sym = req['params']['arguments']['target']['symbol']\n"
                "            res = {'structuredContent': {'repo_prefix': 'demo-gortex', 'edges': ["
                "{'kind': 'calls', 'from': 'demo-gortex/a.py::c1', 'to': f'demo-gortex/b.py::{sym}'}]}}\n"
                "        else: res = {}\n"
                "        print(json.dumps({'jsonrpc': '2.0', 'id': req['id'], 'result': res}), flush=True)\n",
            )
            custom_stub = make_stub(
                "semgrep",
                "import json, sys\n"
                "args = sys.argv[1:]\n"
                "if '--version' in args: print('semgrep 1.0.0')\n"
                "elif args[0] == 'index': print(json.dumps({'ok': True}))\n"
                "elif args[0] == 'callers':\n"
                "    print(json.dumps({'items': [{'file': 'a.py', 'symbol': 'c1'}], 'truncated': False}))\n",
            )

            out_dir = root / "out-acc"
            out_dir.mkdir()
            cfg = {
                "gitnexus": str(gn_stub),
                "graphify": str(gr_stub),
                "gortex": str(gx_stub),
                "custom_peers": {
                    "semgrep": {
                        "binary": str(custom_stub),
                        "build": ["{binary}", "index", "{root}"],
                        "callers": ["{binary}", "callers", "{symbol}", "{root}"],
                    }
                },
                "repositories": [{"name": "demo", "path": str(repo), "revision": commit}],
            }
            args = parse_args(["accuracy", "--config", "c.json", "--out", str(out_dir), "--manifest", str(manifest_path)])
            accuracy_mode(args, cfg, out_dir, Recorder(out_dir))
            summary = json.loads((out_dir / "summary.json").read_text())
            self.assertEqual(summary["mode"], "accuracy")
            for peer in ("gitnexus", "graphify", "gortex"):
                cli_cell = summary["cells"][f"demo/{peer}/cli"]
                self.assertEqual(cli_cell["by_stratum"]["direct"]["f1"], 1.0, peer)
                self.assertEqual(cli_cell["unverified_cells"], 0, peer)
                mcp_cell = summary["cells"][f"demo/{peer}/mcp"]
                self.assertEqual(mcp_cell["status"], "measured", peer)
                self.assertEqual(mcp_cell["by_stratum"]["direct"]["f1"], 1.0, peer)
            custom_cli = summary["cells"]["demo/semgrep/cli"]
            self.assertEqual(custom_cli["by_stratum"]["direct"]["f1"], 1.0)
            self.assertEqual(summary["cells"]["demo/semgrep/mcp"]["status"], "not_supported")

    def test_latency_mode_runs_local_peer_and_custom_peer_under_gates(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo = root / "src-repo"
            repo.mkdir()
            (repo / "app.py").write_text("def hello():\n    return 1\n")
            subprocess.run(["git", "init", "-q"], cwd=repo, check=True)
            subprocess.run(["git", "config", "user.email", "test@example.com"], cwd=repo, check=True)
            subprocess.run(["git", "config", "user.name", "Test"], cwd=repo, check=True)
            subprocess.run(["git", "add", "app.py"], cwd=repo, check=True)
            subprocess.run(["git", "commit", "-q", "-m", "init"], cwd=repo, check=True)
            commit = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=repo, text=True).strip()

            gn_stub = root / "stub_gitnexus.py"
            gn_stub.write_text(
                "#!/usr/bin/env python3\n"
                "import json, pathlib, sys\n"
                "args = sys.argv[1:]\n"
                "if '--version' in args: print('gitnexus 1.6.9')\n"
                "elif args[0] == 'analyze': print(json.dumps({'ok': True}))\n"
                "elif args[0] == 'context':\n"
                "    q = args[1]\n"
                "    p = pathlib.Path('gt_python/m0.py')\n"
                "    if p.exists() and q in p.read_text():\n"
                "        print(json.dumps({'status': 'found', 'symbol': {'name': q, 'filePath': 'gt_python/m0.py'}}))\n"
                "    else:\n"
                "        print(json.dumps({'error': f\"Symbol '{q}' not found\"}))\n"
            )
            gn_stub.chmod(gn_stub.stat().st_mode | stat.S_IEXEC)

            custom_stub = root / "stub_aider.py"
            custom_stub.write_text(
                "#!/usr/bin/env python3\n"
                "import json, pathlib, sys\n"
                "args = sys.argv[1:]\n"
                "if '--version' in args: print('aider 0.1.0')\n"
                "elif args[0] == 'index': print(json.dumps({'ok': True}))\n"
                "elif args[0] == 'search':\n"
                "    q = args[1]\n"
                "    p = pathlib.Path('gt_python/m0.py')\n"
                "    items = [{'file': 'gt_python/m0.py', 'symbol': q}] if p.exists() and q in p.read_text() else []\n"
                "    print(json.dumps({'items': items, 'truncated': False}))\n"
            )
            custom_stub.chmod(custom_stub.stat().st_mode | stat.S_IEXEC)

            cfg = {
                "gitnexus": str(gn_stub),
                "custom_peers": {
                    "aider": {
                        "binary": str(custom_stub),
                        "build": ["{binary}", "index", "{root}"],
                        "search": ["{binary}", "search", "{query}", "{root}"],
                    }
                },
                "repositories": [{"name": "demo", "path": str(repo), "revision": commit}],
            }
            out_dir = root / "out-lat"
            out_dir.mkdir()
            args = parse_args(["--mode", "latency", "--config", "c.json", "--out", str(out_dir),
                               "--repeat", "2", "--aa-rounds", "2", "--max-load", "50.0"])
            latency_mode(args, cfg, out_dir, Recorder(out_dir), load_fn=lambda: (0.4, 0.3, 0.2))
            summary = json.loads((out_dir / "summary.json").read_text())
            self.assertTrue(summary["load_gate"]["passed"])
            self.assertEqual(summary["noise_floor"]["status"], "calibrated")
            self.assertEqual(summary["cells"]["gitnexus/edit"]["n"], 2)
            self.assertEqual(summary["cells"]["aider/edit"]["n"], 2)
            self.assertIn("aider_vs_gitnexus/edit", summary["comparisons"])
            binaries = json.loads((out_dir / "binaries.json").read_text())
            self.assertIn("gitnexus", binaries)
            self.assertIn("aider", binaries)


class CbmPersistenceTests(unittest.TestCase):
    def test_cbm_adapter_persistence_flag(self):
        root = Path("/tmp/demo-repo")
        state = Path("/tmp/demo-state")
        # Persistent store is enabled by default so separate CLI/MCP invocations see the index.
        default_adapter = Adapter("cbm", "/usr/bin/cbm", root, state, "proj")
        self.assertTrue(default_adapter.cbm_persistence)
        default_cmd = default_adapter.build(True)
        self.assertIn("--persistence", default_cmd)
        self.assertEqual(default_cmd[default_cmd.index("--persistence") + 1], "true")

        disabled_adapter = Adapter("cbm", "/usr/bin/cbm", root, state, "proj", cbm_persistence=False)
        self.assertFalse(disabled_adapter.cbm_persistence)
        disabled_cmd = disabled_adapter.build(True)
        self.assertIn("--persistence", disabled_cmd)
        self.assertEqual(disabled_cmd[disabled_cmd.index("--persistence") + 1], "false")

    def test_parse_args_cbm_persistence_flag(self):
        default_args = parse_args(["--config", "c.json", "--out", "o"])
        self.assertFalse(default_args.cbm_persistence)

        enabled_args = parse_args(["--config", "c.json", "--out", "o", "--cbm-persistence"])
        self.assertTrue(enabled_args.cbm_persistence)

        lat_args = parse_args(["latency", "--config", "c.json", "--out", "o", "--cbm-persistence"])
        self.assertTrue(lat_args.cbm_persistence)

    def test_measure_cbm_store_bytes_sums_cache_and_repo_artifact(self):
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            root = base / "repo"
            state = base / "state"
            root.mkdir()
            state.mkdir()

            empty = measure_cbm_store_bytes(root, state)
            self.assertEqual(empty, {"cache_dir_bytes": 0, "repo_artifact_bytes": 0, "total_bytes": 0})

            cache_dir = state / "cbm"
            cache_dir.mkdir(parents=True)
            (cache_dir / "index.db").write_bytes(b"a" * 120)

            repo_store = root / ".codebase-memory"
            repo_store.mkdir(parents=True)
            (repo_store / "graph.db.zst").write_bytes(b"b" * 380)

            measured = measure_cbm_store_bytes(root, state)
            self.assertEqual(measured["cache_dir_bytes"], 120)
            self.assertEqual(measured["repo_artifact_bytes"], 380)
            self.assertEqual(measured["total_bytes"], 500)

    def test_latency_mode_records_cbm_store_size_with_persistence(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo = root / "demo-repo"
            repo.mkdir()
            (repo / "hello.py").write_text("def hello():\n    return 1\n")
            subprocess.run(["git", "init", "-q"], cwd=repo, check=True)
            subprocess.run(["git", "config", "user.email", "t@example.com"], cwd=repo, check=True)
            subprocess.run(["git", "config", "user.name", "Test"], cwd=repo, check=True)
            subprocess.run(["git", "add", "."], cwd=repo, check=True)
            subprocess.run(["git", "commit", "-q", "-m", "init"], cwd=repo, check=True)
            commit = subprocess.run(
                ["git", "rev-parse", "HEAD"], cwd=repo, check=True, text=True, capture_output=True
            ).stdout.strip()

            cbm_stub = root / "cbm-stub"
            cbm_stub.write_text(
                "#!/usr/bin/env python3\n"
                "import json, os, pathlib, sys\n"
                "args = sys.argv[1:]\n"
                "if args and args[0] == '--version':\n"
                "    print('codebase-memory-mcp 0.6.1')\n"
                "elif len(args) >= 2 and args[0] == 'cli' and args[1] == 'index_repository':\n"
                "    p_idx = args.index('--persistence')\n"
                "    if args[p_idx + 1] != 'true':\n"
                "        sys.exit(2)\n"
                "    repo_path = pathlib.Path(args[args.index('--repo-path') + 1])\n"
                "    store = repo_path / '.codebase-memory'\n"
                "    store.mkdir(parents=True, exist_ok=True)\n"
                "    (store / 'graph.db.zst').write_bytes(b'z' * 256)\n"
                "    cache = pathlib.Path(os.environ['CBM_CACHE_DIR'])\n"
                "    cache.mkdir(parents=True, exist_ok=True)\n"
                "    (cache / 'proj.db').write_bytes(b'c' * 64)\n"
                "    print(json.dumps({'ok': True}))\n"
                "elif len(args) >= 2 and args[0] == 'cli' and args[1] == 'search_graph':\n"
                "    pat = args[args.index('--name-pattern') + 1].strip('^$').replace('\\\\', '')\n"
                "    p = pathlib.Path('gt_python/m0.py')\n"
                "    rows = [{'file_path': 'gt_python/m0.py', 'name': pat}] if p.exists() and pat in p.read_text() else []\n"
                "    print(json.dumps({'results': rows, 'total': len(rows)}))\n"
            )
            cbm_stub.chmod(cbm_stub.stat().st_mode | stat.S_IEXEC)

            cfg = {
                "cbm": str(cbm_stub),
                "repositories": [{"name": "demo", "path": str(repo), "revision": commit}],
            }
            out_dir = root / "out-cbm"
            out_dir.mkdir()
            args = parse_args(["--mode", "latency", "--config", "c.json", "--out", str(out_dir),
                               "--repeat", "2", "--aa-rounds", "2", "--max-load", "50.0", "--cbm-persistence"])
            latency_mode(args, cfg, out_dir, Recorder(out_dir), load_fn=lambda: (0.2, 0.2, 0.2))
            summary = json.loads((out_dir / "summary.json").read_text())
            self.assertIn("store_sizes", summary)
            self.assertEqual(summary["store_sizes"]["demo-cbm"]["repo_artifact_bytes"], 256)
            self.assertEqual(summary["store_sizes"]["demo-cbm"]["cache_dir_bytes"], 64)
            self.assertEqual(summary["store_sizes"]["demo-cbm"]["total_bytes"], 320)
            size_file = out_dir / "demo-cbm" / "cbm-store-size.json"
            self.assertTrue(size_file.exists())
            self.assertEqual(json.loads(size_file.read_text())["total_bytes"], 320)


class HarnessRemediationTests(unittest.TestCase):
    def _init_git_repo(self, repo: Path) -> str:
        repo.mkdir(parents=True, exist_ok=True)
        (repo / "app.py").write_text("def hello():\n    return 1\n")
        subprocess.run(["git", "init", "-q"], cwd=repo, check=True)
        subprocess.run(["git", "config", "user.email", "t@example.com"], cwd=repo, check=True)
        subprocess.run(["git", "config", "user.name", "Test"], cwd=repo, check=True)
        subprocess.run(["git", "add", "."], cwd=repo, check=True)
        subprocess.run(["git", "commit", "-q", "-m", "init"], cwd=repo, check=True)
        return subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=repo, text=True).strip()

    def _make_gortex_daemon_stub(self, root: Path, log_file: Path, *, fail_start: bool = False) -> Path:
        stub = root / "stub_gortex.py"
        stub.write_text(
            "#!/usr/bin/env python3\n"
            "import json, os, pathlib, sys\n"
            f"log = pathlib.Path({str(log_file)!r})\n"
            f"fail_start = {fail_start!r}\n"
            "args = sys.argv[1:]\n"
            "if args in (['--version'], ['version']):\n"
            "    print('gortex 0.64.3')\n"
            "    sys.exit(0)\n"
            "state = pathlib.Path(os.environ['GORTEX_HOME'])\n"
            "state.mkdir(parents=True, exist_ok=True)\n"
            "flag = state / 'daemon.running'\n"
            "with log.open('a') as f:\n"
            "    f.write(' '.join(args[:3]) + '\\n')\n"
            "if args[:2] == ['daemon', 'start']:\n"
            "    if fail_start:\n"
            "        sys.exit(1)\n"
            "    flag.write_text('up')\n"
            "    sys.exit(0)\n"
            "if args[:2] == ['daemon', 'status']:\n"
            "    sys.exit(0 if flag.exists() else 1)\n"
            "if args[:2] == ['daemon', 'stop']:\n"
            "    if flag.exists():\n"
            "        flag.unlink()\n"
            "    sys.exit(0)\n"
            "if not flag.exists():\n"
            "    sys.stderr.write('daemon not running\\n')\n"
            "    sys.exit(1)\n"
            "if args[0] == 'track' or args[0] == 'call':\n"
            "    print(json.dumps({'ok': True}))\n"
            "elif args[:2] == ['query', 'symbol']:\n"
            "    q = args[2]\n"
            "    results = []\n"
            "    for rel in ('gt_python/m0.py', 'audit_cases/python.py', 'audit_cases/renamed.py',\n"
            "                'audit_cases/go.go', 'audit_cases/rust.rs', 'audit_cases/typescript.ts'):\n"
            "        p = pathlib.Path(rel)\n"
            "        if p.exists() and q in p.read_text():\n"
            "            results.append({'file_path': rel, 'name': q})\n"
            "    print(json.dumps({'results': results, '_truncated_by_budget': False}))\n"
            "elif args[:2] == ['query', 'callers']:\n"
            "    print(json.dumps({'edges': [], 'nodes': []}))\n"
            "elif args[0] == 'mcp':\n"
            "    for line in sys.stdin:\n"
            "        req = json.loads(line)\n"
            "        if 'id' not in req:\n"
            "            continue\n"
            "        m = req['method']\n"
            "        if m == 'initialize':\n"
            "            res = {'protocolVersion': '2025-11-25', 'capabilities': {}}\n"
            "        elif m == 'tools/list':\n"
            "            res = {'tools': [{'name': 'search'}, {'name': 'relations'}]}\n"
            "        elif m == 'tools/call':\n"
            "            q = req['params']['arguments']['query']\n"
            "            results = []\n"
            "            for rel in ('audit_cases/python.py', 'audit_cases/go.go', 'audit_cases/rust.rs', 'audit_cases/typescript.ts'):\n"
            "                p = pathlib.Path(rel)\n"
            "                if p.exists() and q in p.read_text():\n"
            "                    results.append({'file_path': rel, 'name': q})\n"
            "            res = {'structuredContent': {'results': results, '_truncated_by_budget': False}}\n"
            "        else:\n"
            "            res = {}\n"
            "        print(json.dumps({'jsonrpc': '2.0', 'id': req['id'], 'result': res}), flush=True)\n"
        )
        stub.chmod(stub.stat().st_mode | stat.S_IEXEC)
        return stub

    def test_daemon_lifecycle_in_edit_latency_latency_and_campaign_modes(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            commit = self._init_git_repo(root / "repo")

            # 1. latency_mode
            lat_log = root / "lat.log"
            gx_lat = self._make_gortex_daemon_stub(root, lat_log)
            cfg = {"gortex": str(gx_lat), "repositories": [{"name": "demo", "path": str(root / "repo"), "revision": commit}]}
            out_lat = root / "out-lat"
            out_lat.mkdir()
            args = parse_args(["--mode", "latency", "--config", "c.json", "--out", str(out_lat),
                               "--repeat", "2", "--aa-rounds", "2", "--max-load", "50.0"])
            latency_mode(args, cfg, out_lat, Recorder(out_lat), load_fn=lambda: (0.2, 0.2, 0.2))
            lat_events = lat_log.read_text().splitlines()
            self.assertIn("daemon start --detach", lat_events)
            self.assertIn("daemon stop", lat_events)
            self.assertLess(lat_events.index("daemon start --detach"),
                            next(i for i, e in enumerate(lat_events) if e.startswith("track ")))
            self.assertEqual(lat_events[-1], "daemon stop")
            lat_summary = json.loads((out_lat / "summary.json").read_text())
            self.assertEqual(lat_summary["cells"]["gortex/edit"]["n"], 2)
            self.assertEqual(lat_summary["cells"]["gortex/restore"]["n"], 2)

            # 2. edit_latency
            el_log = root / "el.log"
            gx_el = self._make_gortex_daemon_stub(root, el_log)
            cfg_el = {"gortex": str(gx_el), "repositories": [{"name": "demo", "path": str(root / "repo"), "revision": commit}]}
            out_el = root / "out-el"
            out_el.mkdir()
            args_el = parse_args(["--mode", "edit-latency", "--config", "c.json", "--out", str(out_el), "--repeat", "4"])
            edit_latency(args_el, cfg_el, out_el, Recorder(out_el))
            el_events = el_log.read_text().splitlines()
            self.assertIn("daemon start --detach", el_events)
            self.assertLess(el_events.index("daemon start --detach"),
                            next(i for i, e in enumerate(el_events) if e.startswith("track ")))
            self.assertEqual(el_events[-1], "daemon stop")

            # 3. campaign mode
            camp_log = root / "camp.log"
            gx_camp = self._make_gortex_daemon_stub(root, camp_log)
            cfg_path = root / "camp.json"
            cfg_path.write_text(json.dumps({
                "gortex": str(gx_camp),
                "repositories": [{"name": "demo", "path": str(root / "repo"), "revision": commit}],
            }))
            out_camp = root / "out-camp"
            bench_main(["--mode", "campaign", "--config", str(cfg_path), "--out", str(out_camp), "--repeat", "3"])
            camp_events = camp_log.read_text().splitlines()
            self.assertIn("daemon start --detach", camp_events)
            self.assertLess(camp_events.index("daemon start --detach"),
                            next(i for i, e in enumerate(camp_events) if e.startswith("track ")))
            self.assertEqual(camp_events[-1], "daemon stop")

    def test_daemon_start_failure_skips_cold_build_and_exception_stops_daemon(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            commit = self._init_git_repo(root / "repo")

            # Startup failure in latency_mode records cold_failed and skips cold build.
            fail_log = root / "fail.log"
            gx_fail = self._make_gortex_daemon_stub(root, fail_log, fail_start=True)
            cfg_fail = {"gortex": str(gx_fail), "repositories": [{"name": "demo", "path": str(root / "repo"), "revision": commit}]}
            out_fail = root / "out-fail"
            out_fail.mkdir()
            args = parse_args(["--mode", "latency", "--config", "c.json", "--out", str(out_fail),
                               "--repeat", "2", "--aa-rounds", "2", "--max-load", "50.0"])
            latency_mode(args, cfg_fail, out_fail, Recorder(out_fail), load_fn=lambda: (0.2, 0.2, 0.2))
            events = fail_log.read_text().splitlines()
            self.assertFalse(any(e.startswith("track ") for e in events), events)
            report = json.loads((out_fail / "latency.json").read_text())
            self.assertEqual(report["unbalanced"][0]["cold_failed"], ["gortex"])

            # Startup failure in campaign mode records index_failed and skips cold build.
            camp_fail_log = root / "camp-fail.log"
            gx_camp_fail = self._make_gortex_daemon_stub(root, camp_fail_log, fail_start=True)
            cfg_path = root / "camp-fail.json"
            cfg_path.write_text(json.dumps({
                "gortex": str(gx_camp_fail),
                "repositories": [{"name": "demo", "path": str(root / "repo"), "revision": commit}],
            }))
            out_camp = root / "out-camp-fail"
            bench_main(["--mode", "campaign", "--config", str(cfg_path), "--out", str(out_camp), "--repeat", "3"])
            camp_events = camp_fail_log.read_text().splitlines()
            self.assertFalse(any(e.startswith("track ") for e in camp_events), camp_events)
            checks = json.loads((out_camp / "checks.json").read_text())
            self.assertEqual(checks, [{"cell": "demo-gortex", "status": "index_failed"}])

            # Exception during latency rounds still stops the daemon via run_at_exit.
            exc_log = root / "exc.log"
            gx_exc = self._make_gortex_daemon_stub(root, exc_log, fail_start=False)
            cfg_exc = {"gortex": str(gx_exc), "repositories": [{"name": "demo", "path": str(root / "repo"), "revision": commit}]}
            out_exc = root / "out-exc"
            out_exc.mkdir()
            args_exc = parse_args(["--mode", "latency", "--config", "c.json", "--out", str(out_exc),
                                   "--repeat", "2", "--aa-rounds", "2", "--max-load", "50.0"])
            def boom():
                raise RuntimeError("injected failure")
            with self.assertRaisesRegex(RuntimeError, "injected failure"):
                latency_mode(args_exc, cfg_exc, out_exc, Recorder(out_exc), load_fn=boom)
            exc_events = exc_log.read_text().splitlines()
            self.assertIn("daemon start --detach", exc_events)
            self.assertEqual(exc_events[-1], "daemon stop")

    def test_devmap_scoped_path_prefix_for_restore_and_delete_checks(self):
        ctx = PeerContext(binary="/bin/devmap", root=Path("/r"), state=Path("/s"), project="p", db=Path("/s/d.db"))
        plugin = get_plugin("devmap")
        unscoped = plugin.search_command(ctx, "sym").argv
        self.assertNotIn("--path", unscoped)
        scoped = plugin.search_command(ctx, "sym", path_prefix="gt_python").argv
        self.assertEqual(scoped[-2:], ["--path", "gt_python"])

        adapter = Adapter("devmap", "/bin/devmap", Path("/r"), Path("/s"), "p")
        adapter.db = Path("/s/d.db")
        self.assertEqual(adapter.search("sym", path_prefix="audit_cases")[-2:], ["--path", "audit_cases"])

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            commit = self._init_git_repo(root / "repo")

            def make_devmap_stub(name: str, *, hole_inside_fixture: bool = False) -> Path:
                stub = root / f"{name}.py"
                stub.write_text(
                    "#!/usr/bin/env python3\n"
                    "import json, pathlib, sys\n"
                    f"hole_inside = {hole_inside_fixture!r}\n"
                    "args = sys.argv[1:]\n"
                    "if '--version' in args:\n"
                    "    print('stub-devmap 0.1.0')\n"
                    "elif 'paths' in args:\n"
                    "    r = args[-1]\n"
                    "    print(json.dumps({'root': r, 'db_path': str(pathlib.Path(r).parent / 'devmap.sqlite')}))\n"
                    "elif 'build' in args:\n"
                    "    print(json.dumps({'ok': True}))\n"
                    "elif 'search' in args:\n"
                    "    q = args[args.index('search') + 1]\n"
                    "    path_filter = args[args.index('--path') + 1] if '--path' in args else None\n"
                    "    items = []\n"
                    "    for rel in ('gt_python/m0.py', 'audit_cases/python.py', 'audit_cases/renamed.py',\n"
                    "                'audit_cases/go.go', 'audit_cases/rust.rs', 'audit_cases/typescript.ts'):\n"
                    "        if path_filter and not rel.startswith(path_filter):\n"
                    "            continue\n"
                    "        p = pathlib.Path(rel)\n"
                    "        if p.exists() and q in p.read_text():\n"
                    "            items.append({'file_path': rel, 'symbol_name': q})\n"
                    "    # Unscoped empty searches hit an unrelated oversized file -> Unavailable.\n"
                    "    # Scoped empty searches return Available unless a hole exists inside the fixture dir.\n"
                    "    if items:\n"
                    "        res = 'Available'\n"
                    "    elif path_filter in ('gt_python', 'audit_cases') and not hole_inside:\n"
                    "        res = 'Available'\n"
                    "    else:\n"
                    "        res = 'Unavailable'\n"
                    "    print(json.dumps({'items': items, 'truncated': False, 'resolution': res,\n"
                    "                      'total': len(items), 'shown': len(items), 'hidden': 0}))\n"
                    "elif 'impact' in args:\n"
                    "    print(json.dumps({'items': [], 'truncated': False, 'hidden': 0, 'resolution': 'Available'}))\n"
                    "elif 'mcp' in args:\n"
                    "    for line in sys.stdin:\n"
                    "        req = json.loads(line)\n"
                    "        if 'id' not in req: continue\n"
                    "        m = req['method']\n"
                    "        if m == 'initialize': res = {'protocolVersion': '2025-11-25', 'capabilities': {}}\n"
                    "        elif m == 'tools/list': res = {'tools': [{'name': 'devmap_search'}, {'name': 'devmap_impact'}]}\n"
                    "        elif m == 'tools/call':\n"
                    "            q = req['params']['arguments']['query']\n"
                    "            items = []\n"
                    "            for rel in ('audit_cases/python.py', 'audit_cases/go.go', 'audit_cases/rust.rs', 'audit_cases/typescript.ts'):\n"
                    "                p = pathlib.Path(rel)\n"
                    "                if p.exists() and q in p.read_text():\n"
                    "                    items.append({'file_path': rel, 'symbol_name': q})\n"
                    "            res = {'structuredContent': {'items': items, 'truncated': False, 'resolution': 'Available',\n"
                    "                                         'total': len(items), 'shown': len(items), 'hidden': 0}}\n"
                    "        else: res = {}\n"
                    "        print(json.dumps({'jsonrpc': '2.0', 'id': req['id'], 'result': res}), flush=True)\n"
                )
                stub.chmod(stub.stat().st_mode | stat.S_IEXEC)
                return stub

            # Latency mode passes restore when scoped avoids unrelated oversized files.
            stub_ok = make_devmap_stub("devmap_ok", hole_inside_fixture=False)
            out_lat = root / "out-lat"
            out_lat.mkdir()
            cfg = {"devmap": str(stub_ok), "repositories": [{"name": "demo", "path": str(root / "repo"), "revision": commit}]}
            args = parse_args(["--mode", "latency", "--config", "c.json", "--out", str(out_lat),
                               "--repeat", "2", "--aa-rounds", "2", "--max-load", "50.0"])
            latency_mode(args, cfg, out_lat, Recorder(out_lat), load_fn=lambda: (0.2, 0.2, 0.2))
            summary = json.loads((out_lat / "summary.json").read_text())
            self.assertEqual(summary["cells"]["devmap/restore"]["n"], 2)
            self.assertEqual(summary["cells"]["devmap/restore"]["failed"], 0)

            # Holes inside gt_python still fail verification (Unavailable is never accepted).
            stub_hole = make_devmap_stub("devmap_hole", hole_inside_fixture=True)
            out_hole = root / "out-hole"
            out_hole.mkdir()
            cfg_hole = {"devmap": str(stub_hole), "repositories": [{"name": "demo", "path": str(root / "repo"), "revision": commit}]}
            args_hole = parse_args(["--mode", "latency", "--config", "c.json", "--out", str(out_hole),
                                    "--repeat", "2", "--aa-rounds", "2", "--max-load", "50.0"])
            latency_mode(args_hole, cfg_hole, out_hole, Recorder(out_hole), load_fn=lambda: (0.2, 0.2, 0.2))
            summary_hole = json.loads((out_hole / "summary.json").read_text())
            self.assertEqual(summary_hole["cells"]["devmap/restore"]["n"], 0)
            self.assertEqual(summary_hole["cells"]["devmap/restore"]["failed"], 2)

            # Campaign mode passes --path audit_cases on empty and delete checks.
            cfg_path = root / "camp.json"
            cfg_path.write_text(json.dumps(cfg))
            out_camp = root / "out-camp"
            bench_main(["--mode", "campaign", "--config", str(cfg_path), "--out", str(out_camp), "--repeat", "3"])
            checks = json.loads((out_camp / "checks.json").read_text())
            delete_checks = [c for c in checks if c["cell"] == "demo-devmap-delete"]
            restore_checks = [c for c in checks if c["cell"] == "demo-devmap-restore"]
            self.assertEqual(len(delete_checks), 3)
            self.assertTrue(all(c.get("passed") is True for c in delete_checks), delete_checks)
            self.assertEqual(len(restore_checks), 3)
            self.assertTrue(all(c.get("passed") is True for c in restore_checks), restore_checks)

    def test_graphify_exit_code_4_not_found_passes_while_crash_and_timeout_fail(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            recorder = Recorder(root)

            # Exit code 4 with not-found on stdout qualifies as passed for expected=set().
            rec_stdout = recorder.command(
                "graphify-notfound-stdout",
                [sys.executable, "-c", "import sys; print(\"Node 'gt_python_edit_r0' not found\"); sys.exit(4)"],
                root, os.environ.copy(),
            )
            self.assertEqual(rec_stdout["exit_code"], 4)
            payload = recorder.read_output(rec_stdout, "graphify")
            checked = qualify_search(rec_stdout, "graphify", payload, set())
            self.assertTrue(checked["passed"])
            self.assertEqual(rec_stdout["semantic_status"], "passed")

            # Exit code 4 with not-found on stderr also qualifies as passed.
            rec_stderr = recorder.command(
                "graphify-notfound-stderr",
                [sys.executable, "-c", "import sys; sys.stderr.write(\"Node 'gt_python_edit_r0' not found.\\n\"); sys.exit(4)"],
                root, os.environ.copy(),
            )
            payload_err = recorder.read_output(rec_stderr, "graphify")
            checked_err = qualify_search(rec_stderr, "graphify", payload_err, set())
            self.assertTrue(checked_err["passed"])

            # Non-zero crash with traceback must still raise BenchError.
            rec_crash = recorder.command(
                "graphify-crash",
                [sys.executable, "-c", "import sys; sys.stderr.write('Traceback (most recent call last):\\nRuntimeError: boom\\n'); sys.exit(1)"],
                root, os.environ.copy(),
            )
            with self.assertRaises(BenchError):
                recorder.read_output(rec_crash, "graphify")

            # Timed-out command must still raise BenchError even if stdout has not-found text.
            rec_timeout = recorder.command(
                "graphify-timeout",
                [sys.executable, "-c", "import sys, time; print(\"Node 'x' not found\", flush=True); time.sleep(5)"],
                root, os.environ.copy(), timeout=0.05,
            )
            self.assertTrue(rec_timeout["timed_out"])
            with self.assertRaises(BenchError):
                recorder.read_output(rec_timeout, "graphify")

            # Non-graphify tool with exit code 4 and matching text must still raise BenchError.
            with self.assertRaises(BenchError):
                recorder.read_output(rec_stdout, "devmap")

    def test_timeout_flag_default_validation_and_propagation(self):
        default_args = parse_args(["--config", "c.json", "--out", "o"])
        self.assertEqual(default_args.timeout, 600.0)

        custom_args = parse_args(["latency", "--config", "c.json", "--out", "o", "--timeout", "123.5"])
        self.assertEqual(custom_args.timeout, 123.5)

        for bad in ("0", "-1", "-0.5", "nan", "inf"):
            with self.subTest(bad=bad), self.assertRaises(SystemExit):
                parse_args(["--config", "c.json", "--out", "o", "--timeout", bad])

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            recorder = Recorder(root, default_timeout=0.05)
            rec = recorder.command(
                "honors-default-timeout",
                [sys.executable, "-c", "import time; time.sleep(5)"],
                root, os.environ.copy(),
            )
            self.assertTrue(rec["timed_out"])
            self.assertFalse(rec["ok"])

    def test_multi_repo_latency_isolates_cells_and_comparisons_without_pooling(self):
        # Unit test: summarize_latency groups by repository when multiple repos are present.
        samples = [
            {"repository": "repo_a", "arm": "devmap", "scenario": "edit", "position": 0, "wall_ms": 10.0, "verified": True},
            {"repository": "repo_a", "arm": "devmap", "scenario": "edit", "position": 1, "wall_ms": 12.0, "verified": True},
            {"repository": "repo_b", "arm": "devmap", "scenario": "edit", "position": 0, "wall_ms": 100.0, "verified": True},
            {"repository": "repo_b", "arm": "devmap", "scenario": "edit", "position": 1, "wall_ms": 120.0, "verified": True},
        ]
        grouped = summarize_latency(samples, bootstrap_resamples=200, seed=1)
        self.assertEqual(set(grouped.keys()), {"repo_a/devmap/edit", "repo_b/devmap/edit"})
        self.assertEqual(grouped["repo_a/devmap/edit"]["n"], 2)
        self.assertEqual(grouped["repo_a/devmap/edit"]["median_ms"], 11.0)
        self.assertEqual(grouped["repo_b/devmap/edit"]["n"], 2)
        self.assertEqual(grouped["repo_b/devmap/edit"]["median_ms"], 110.0)

        # End-to-end latency_mode with two repositories produces separate cells and comparisons.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            commit_a = self._init_git_repo(root / "repo_a")
            commit_b = self._init_git_repo(root / "repo_b")

            stub = root / "stub_devmap.py"
            stub.write_text(
                "#!/usr/bin/env python3\n"
                "import json, pathlib, sys\n"
                "args = sys.argv[1:]\n"
                "if '--version' in args:\n"
                "    print('stub-devmap 0.1.0')\n"
                "elif 'paths' in args:\n"
                "    r = args[-1]\n"
                "    print(json.dumps({'root': r, 'db_path': str(pathlib.Path(r).parent / 'devmap.sqlite')}))\n"
                "elif 'build' in args:\n"
                "    print(json.dumps({'ok': True}))\n"
                "elif 'search' in args:\n"
                "    q = args[args.index('search') + 1]\n"
                "    p = pathlib.Path('gt_python/m0.py')\n"
                "    items = [{'file_path': 'gt_python/m0.py', 'symbol_name': q}] if p.exists() and q in p.read_text() else []\n"
                "    print(json.dumps({'items': items, 'truncated': False, 'resolution': 'Available',\n"
                "                      'total': len(items), 'shown': len(items), 'hidden': 0}))\n"
            )
            stub.chmod(stub.stat().st_mode | stat.S_IEXEC)

            cfg = {
                "devmap": str(stub),
                "devmap_b": str(stub),
                "repositories": [
                    {"name": "repo_a", "path": str(root / "repo_a"), "revision": commit_a},
                    {"name": "repo_b", "path": str(root / "repo_b"), "revision": commit_b},
                ],
            }
            out_dir = root / "out-multi"
            out_dir.mkdir()
            args = parse_args(["--mode", "latency", "--config", "c.json", "--out", str(out_dir),
                               "--repeat", "2", "--aa-rounds", "2", "--max-load", "50.0"])
            latency_mode(args, cfg, out_dir, Recorder(out_dir), load_fn=lambda: (0.2, 0.2, 0.2))

            recorded_samples = json.loads((out_dir / "samples.json").read_text())
            self.assertTrue(all("repository" in row for row in recorded_samples))
            self.assertEqual({row["repository"] for row in recorded_samples}, {"repo_a", "repo_b"})

            summary = json.loads((out_dir / "summary.json").read_text())
            for repo_name in ("repo_a", "repo_b"):
                for arm in ("devmap", "devmap_b"):
                    for scenario in ("edit", "restore"):
                        key = f"{repo_name}/{arm}/{scenario}"
                        self.assertIn(key, summary["cells"])
                        self.assertEqual(summary["cells"][key]["n"], 2)
                for scenario in ("edit", "restore"):
                    comp_key = f"{repo_name}/devmap_b_vs_devmap/{scenario}"
                    self.assertIn(comp_key, summary["comparisons"])
            self.assertNotIn("devmap/edit", summary["cells"])
            self.assertNotIn("devmap_b_vs_devmap/edit", summary["comparisons"])


if __name__ == "__main__":
    unittest.main()
