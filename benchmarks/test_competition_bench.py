"""Negative controls for the benchmark's evidence and process boundaries."""
import argparse
import json
import os
from pathlib import Path
import sys
import tempfile
import subprocess
import signal
import time
import unittest
from unittest.mock import patch

_BENCH_DIR = str(Path(__file__).resolve().parent)
if _BENCH_DIR not in sys.path:
    sys.path.insert(0, _BENCH_DIR)

from competition_bench import (
    ARMS, Adapter, BenchError, MCP, Recorder, TOOLS,
    affected_tests_projection, callers_projection, counterbalanced_orders,
    fixture_sources, impact_projection, interleaved_eval, qualify_search,
    references_projection, run_rounds, search_projection, source_guard,
    stop, summarize_latency,
)
import ground_truth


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


class GroundTruthPackTests(unittest.TestCase):
    def _init_repo(self, path: Path, files: dict[str, str]) -> str:
        path.mkdir(parents=True, exist_ok=True)
        for rel, content in files.items():
            target = path / rel
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text(content)
        env = {**os.environ, "GIT_AUTHOR_NAME": "bench", "GIT_AUTHOR_EMAIL": "bench@example.com",
               "GIT_COMMITTER_NAME": "bench", "GIT_COMMITTER_EMAIL": "bench@example.com"}
        subprocess.run(["git", "init", "-q"], cwd=path, check=True, env=env)
        subprocess.run(["git", "add", "."], cwd=path, check=True, env=env)
        subprocess.run(["git", "commit", "-q", "-m", "init"], cwd=path, check=True, env=env)
        return subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=path, text=True).strip()

    def _valid_pack(self, repo: str, commit_sha: str) -> dict:
        return {
            "schema_version": ground_truth.PACK_SCHEMA_VERSION,
            "repository": repo,
            "commit_sha": commit_sha,
            "description": "Pinned test pack",
            "references": [{
                "id": "ref-ns-a",
                "symbol": "parse",
                "qualified_symbol": "src/a.py::parse",
                "target_file": "src/a.py",
                "namesake_files": ["src/b.py"],
                "expected": [["src/caller_a.py", "use_a"]],
            }],
            "transitive_impact": [{
                "id": "impact-ns-a",
                "target": "src/a.py::parse",
                "depth": 2,
                "expected": [["src/caller_a.py", "use_a"], ["src/outer.py", "run"]],
            }],
            "affected_tests": [{
                "id": "affected-ns-a",
                "targets": ["src/a.py::parse"],
                "depth": 3,
                "expected": ["tests/test_a.py"],
            }],
        }

    def test_load_pack_validates_and_matches_checkout_sha(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "repo"
            sha = self._init_repo(root, {"src/a.py": "def parse(): return 1\n"})
            pack_path = Path(tmp) / "pack.json"
            pack_path.write_text(json.dumps(self._valid_pack("demo_repo", sha)))
            loaded = ground_truth.load_pack(pack_path, repo_root=root, expected_repo="demo_repo")
            self.assertEqual(loaded["commit_sha"], sha)
            self.assertEqual(loaded["references"][0]["namesake_files"], ["src/b.py"])
            self.assertEqual(loaded["transitive_impact"][0]["depth"], 2)
            self.assertEqual(loaded["affected_tests"][0]["expected"], ["tests/test_a.py"])

    def test_pack_commit_sha_mismatch_is_rejected(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "repo"
            sha = self._init_repo(root, {"src/a.py": "def parse(): return 1\n"})
            wrong_sha = ("0" if sha[0] != "0" else "1") + sha[1:]
            pack_path = Path(tmp) / "pack.json"
            pack_path.write_text(json.dumps(self._valid_pack("demo_repo", wrong_sha)))
            with self.assertRaisesRegex(ground_truth.PackValidationError, "commit SHA mismatch"):
                ground_truth.load_pack(pack_path, repo_root=root, expected_repo="demo_repo")

    def test_invalid_pack_schemas_are_rejected(self):
        valid_sha = "a" * 40
        bad_packs = [
            {**self._valid_pack("demo", valid_sha), "schema_version": 99},
            {**self._valid_pack("demo", "not-a-sha")},
            {**self._valid_pack("../bad", valid_sha)},
            {**self._valid_pack("demo", valid_sha), "references": [{"symbol": "x"}]},
            {**self._valid_pack("demo", valid_sha), "transitive_impact": [{"target": "x", "depth": 0, "expected": []}]},
            {**self._valid_pack("demo", valid_sha), "affected_tests": [{"targets": [], "depth": 2, "expected": []}]},
        ]
        for idx, pack in enumerate(bad_packs):
            with self.subTest(idx=idx), self.assertRaises(ground_truth.PackValidationError):
                ground_truth.validate_pack(pack)

    def test_synthetic_namesakes_generate_collisions_and_truth(self):
        files = ground_truth.sources(7, include_namesakes=True)
        planted = ground_truth.truth(7, include_namesakes=True)
        self.assertIn("gt_python/ns_a.py", files)
        self.assertIn("gt_python/ns_b.py", files)
        self.assertIn("def gt_python_shared()", files["gt_python/ns_a.py"])
        self.assertIn("def gt_python_shared()", files["gt_python/ns_b.py"])
        self.assertEqual(len(planted["references"]), len(ground_truth.LANGUAGES) * 2)
        self.assertEqual(len(planted["transitive_impact"]), len(ground_truth.LANGUAGES))
        self.assertEqual(len(planted["affected_tests"]), len(ground_truth.LANGUAGES))
        # Default synthetic mode remains unchanged for fast smoke runs.
        self.assertNotIn("references", ground_truth.truth(7))

    def test_score_paths_and_aggregate_report_null_for_empty_sets(self):
        empty = ground_truth.score_paths(set(), set())
        self.assertIsNone(empty["precision"])
        self.assertIsNone(empty["recall"])
        missed_all = ground_truth.score_paths({"tests/test_a.py"}, set())
        self.assertIsNone(missed_all["precision"])
        self.assertEqual(missed_all["recall"], 0.0)
        agg = ground_truth.aggregate_scores([
            ground_truth.score_paths({"t1.py", "t2.py"}, {"t1.py", "t3.py"}),
            ground_truth.score_paths({"t4.py"}, {"t4.py"}),
        ])
        self.assertAlmostEqual(agg["precision"], 2 / 3)
        self.assertAlmostEqual(agg["recall"], 2 / 3)


class CompetitorProjectionTests(unittest.TestCase):
    def test_competitor_tools_registered_in_tools_and_arms(self):
        for tool in ("devmap", "codegraph", "cbm", "aider", "semgrep", "serena", "scip"):
            self.assertIn(tool, TOOLS)
        arm_tools = {tool for _, tool in ARMS}
        self.assertTrue({"devmap", "codegraph", "cbm", "aider", "semgrep", "serena", "scip"}.issubset(arm_tools))

    def test_adapter_marks_unsupported_interfaces_none_and_disables_telemetry(self):
        root = Path("/tmp/fake-repo")
        state = Path("/tmp/fake-state")
        semgrep = Adapter("semgrep", "/usr/bin/semgrep", root, state, "proj")
        self.assertIsNone(semgrep.build(True))
        self.assertIsNone(semgrep.impact("foo", 2))
        self.assertIsNone(semgrep.affected_tests(["foo"], 2))
        self.assertIsNone(semgrep.server())
        self.assertIn("--metrics=off", semgrep.references("foo"))

        serena = Adapter("serena", "/usr/bin/serena", root, state, "proj")
        self.assertIsNone(serena.build(True))
        self.assertIsNone(serena.references("foo"))
        self.assertIsNotNone(serena.server())
        self.assertEqual(serena.references_call("foo", "a.py")[0], "find_referencing_symbols")

        aider = Adapter("aider", "/usr/bin/aider", root, state, "proj")
        self.assertIsNone(aider.callers("foo"))
        self.assertIsNone(aider.server())

        devmap = Adapter("devmap", "/usr/bin/devmap", root, state, "proj")
        self.assertIn("--depth", devmap.impact("a.py::foo", 3))
        self.assertIn("affected-tests", devmap.affected_tests(["a.py::foo"], 3))
        self.assertEqual(devmap.impact_call("a.py::foo", 3)[0], "devmap_impact")
        self.assertEqual(devmap.affected_tests_call(["a.py::foo"], 3)[0], "devmap_affected_tests")

    def test_competitor_search_and_reference_projections_strict_and_truncation_aware(self):
        self.assertEqual(
            search_projection("aider", {"definitions": [{"file": "a.py", "symbol": "f"}], "truncated": False}),
            ({("a.py", "f")}, False),
        )
        self.assertEqual(
            search_projection("aider", {"definitions": [], "truncated": True}),
            (set(), True),
        )
        self.assertEqual(
            search_projection("semgrep", {"results": [{"path": "a.py", "extra": {"symbol": "f"}}], "errors": []}),
            ({("a.py", "f")}, False),
        )
        self.assertEqual(
            search_projection("serena", [{"relative_path": "a.py", "name_path": "Mod/f"}]),
            ({("a.py", "f")}, False),
        )
        self.assertEqual(
            search_projection("scip", {"items": [{"file": "a.py", "symbol": "f"}], "truncated": False}),
            ({("a.py", "f")}, False),
        )
        rows, inc, _ = references_projection(
            "semgrep", "parse", "a.py",
            {"results": [{"path": "c.py", "extra": {"enclosing_symbol": "use"}}], "errors": [], "truncated": True},
        )
        self.assertEqual(rows, {("c.py", "use")})
        self.assertTrue(inc)

        rows, inc, _ = references_projection(
            "serena", "parse", "a.py",
            {"references": [{"relative_path": "c.py", "name_path": "Cls/use"}], "truncated": False},
        )
        self.assertEqual(rows, {("c.py", "use")})
        self.assertFalse(inc)

        rows, inc, _ = references_projection(
            "scip", "parse", "a.py",
            {"references": [{"file": "c.py", "symbol": "use"}], "truncated": False},
        )
        self.assertEqual(rows, {("c.py", "use")})
        self.assertFalse(inc)

    def test_malformed_competitor_outputs_raise_bench_error(self):
        bad_search = [
            ("aider", {"definitions": [{"file": "a.py"}], "truncated": False}),
            ("aider", {"definitions": [], "truncated": "no"}),
            ("semgrep", {"results": [], "errors": [{"message": "syntax error"}]}),
            ("semgrep", {"results": [{"path": "a.py", "extra": {}}], "errors": []}),
            ("serena", {"symbols": [{"relative_path": "a.py"}]}),
            ("scip", {"items": [{"file": "a.py"}], "truncated": False}),
        ]
        for tool, payload in bad_search:
            with self.subTest(tool=tool, payload=payload), self.assertRaises(BenchError):
                search_projection(tool, payload)

        bad_refs = [
            ("semgrep", {"results": [], "errors": ["boom"]}),
            ("serena", {"references": [{"name_path": "only_name"}]}),
            ("scip", {"references": [], "truncated": "false"}),
        ]
        for tool, payload in bad_refs:
            with self.subTest(tool=tool, payload=payload), self.assertRaises(BenchError):
                references_projection(tool, "f", "a.py", payload)

    def test_devmap_impact_and_affected_tests_projections(self):
        flat = {
            "items": [
                {"edge_kind": "Calls", "source_file": "b.py", "source_symbol": "b.py::caller", "target_symbol": "a.py::leaf"},
                {"edge_kind": "Calls", "source_file": "c.py", "source_symbol": "c.py::outer", "target_symbol": "b.py::caller"},
                {"edge_kind": "Imports", "source_file": "d.py", "source_symbol": "d.py", "target_symbol": "a.py::leaf"},
            ],
            "truncated": False, "hidden": 0, "resolution": "Available",
        }
        rows, inc, aside = impact_projection("devmap", "a.py::leaf", flat)
        self.assertEqual(rows, {("b.py", "caller"), ("c.py", "outer")})
        self.assertFalse(inc)
        self.assertEqual(aside["non_call_edges"], 1)

        layered = {
            "layers": {
                "resolution": "Available", "truncated": False, "walk_incomplete": "depth cap",
                "items": [{"depth": 1, "nodes": ["b.py::caller"]}, {"depth": 2, "nodes": ["c.py::outer"]}],
            }
        }
        rows, inc, _ = impact_projection("devmap", "a.py::leaf", layered)
        self.assertEqual(rows, {("b.py", "caller"), ("c.py", "outer")})
        self.assertTrue(inc)

        affected = {
            "targets": ["a.py::leaf"],
            "tests": {
                "resolution": "Available", "total": 1, "shown": 1, "hidden": 0, "truncated": False,
                "items": [{"path": "tests/test_a.py", "depth": 2, "reached_symbols": 1}],
            },
            "blast_radius": {},
        }
        paths, inc, _ = affected_tests_projection("devmap", affected)
        self.assertEqual(paths, {"tests/test_a.py"})
        self.assertFalse(inc)

        # Truncated and malformed negative controls.
        affected["tests"]["truncated"] = True
        self.assertTrue(affected_tests_projection("devmap", affected)[1])
        affected["tests"]["resolution"] = "Unavailable"
        with self.assertRaises(BenchError):
            affected_tests_projection("devmap", affected)
        with self.assertRaises(BenchError):
            affected_tests_projection("semgrep", {"tests": {}})


class SpreadReportingTests(unittest.TestCase):
    def test_summarize_latency_emits_relative_spread(self):
        summary = summarize_latency([
            {"arm": "devmap", "scenario": "cli-references", "position": 0, "wall_ms": 10.0, "verified": True},
            {"arm": "devmap", "scenario": "cli-references", "position": 1, "wall_ms": 15.0, "verified": True},
            {"arm": "devmap", "scenario": "cli-references", "position": 0, "wall_ms": 20.0, "verified": True},
            {"arm": "devmap", "scenario": "cli-references", "position": 1, "wall_ms": 1.0, "verified": False},
        ])
        cell = summary["devmap/cli-references"]
        self.assertEqual(cell["n"], 3)
        self.assertAlmostEqual(cell["rel_spread"], 1.0)
        self.assertAlmostEqual(cell["by_position"]["0"]["rel_spread"], 1.0)
        self.assertAlmostEqual(cell["by_position"]["1"]["rel_spread"], 0.0)

    def test_summarize_latency_handles_zero_and_all_failed_spread(self):
        summary = summarize_latency([
            {"arm": "a", "scenario": "mcp-impact", "position": 0, "wall_ms": 0.0, "verified": True},
            {"arm": "b", "scenario": "mcp-impact", "position": 0, "wall_ms": 5.0, "verified": False},
        ])
        self.assertEqual(summary["a/mcp-impact"]["rel_spread"], 0.0)
        self.assertIsNone(summary["b/mcp-impact"]["rel_spread"])


class InterleavedEvalTests(unittest.TestCase):
    def _make_repo(self, path: Path, files: dict[str, str]) -> str:
        path.mkdir(parents=True, exist_ok=True)
        for rel, content in files.items():
            target = path / rel
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text(content)
        env = {**os.environ, "GIT_AUTHOR_NAME": "bench", "GIT_AUTHOR_EMAIL": "bench@example.com",
               "GIT_COMMITTER_NAME": "bench", "GIT_COMMITTER_EMAIL": "bench@example.com"}
        subprocess.run(["git", "init", "-q"], cwd=path, check=True, env=env)
        subprocess.run(["git", "add", "."], cwd=path, check=True, env=env)
        subprocess.run(["git", "commit", "-q", "-m", "init"], cwd=path, check=True, env=env)
        return subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=path, text=True).strip()

    def _write_executable(self, path: Path, body: str) -> str:
        path.write_text(f"#!{sys.executable}\n{body}\n")
        path.chmod(0o755)
        return str(path)

    def test_interleaved_eval_on_two_pinned_repos_with_cli_and_persistent_mcp(self):
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            repo1 = base / "repo_alpha"
            sha1 = self._make_repo(repo1, {
                "src/a.py": "def shared():\n    return 1\n",
                "src/b.py": "def shared():\n    return 2\n",
                "src/caller_a.py": "from src.a import shared\ndef call_a():\n    return shared()\n",
                "tests/test_a.py": "from src.caller_a import call_a\ndef test_a():\n    assert call_a() == 1\n",
            })
            repo2 = base / "repo_beta"
            sha2 = self._make_repo(repo2, {
                "lib/x.py": "def compute():\n    return 10\n",
                "lib/use.py": "from lib.x import compute\ndef use_compute():\n    return compute()\n",
                "tests/test_x.py": "from lib.use import use_compute\ndef test_x():\n    assert use_compute() == 10\n",
            })

            pack1 = base / "pack_alpha.json"
            pack1.write_text(json.dumps({
                "schema_version": 1, "repository": "repo_alpha", "commit_sha": sha1,
                "references": [{"id": "alpha-ref", "symbol": "shared", "qualified_symbol": "src/a.py::shared",
                                "target_file": "src/a.py", "namesake_files": ["src/b.py"],
                                "expected": [["src/caller_a.py", "call_a"]]}],
                "transitive_impact": [{"id": "alpha-imp", "target": "src/a.py::shared", "depth": 2,
                                       "expected": [["src/caller_a.py", "call_a"], ["tests/test_a.py", "test_a"]]}],
                "affected_tests": [{"id": "alpha-aff", "targets": ["src/a.py::shared"], "depth": 3,
                                    "expected": ["tests/test_a.py"]}],
            }))
            pack2 = base / "pack_beta.json"
            pack2.write_text(json.dumps({
                "schema_version": 1, "repository": "repo_beta", "commit_sha": sha2,
                "references": [{"id": "beta-ref", "symbol": "compute", "qualified_symbol": "lib/x.py::compute",
                                "target_file": "lib/x.py", "namesake_files": [],
                                "expected": [["lib/use.py", "use_compute"]]}],
                "transitive_impact": [{"id": "beta-imp", "target": "lib/x.py::compute", "depth": 2,
                                       "expected": [["lib/use.py", "use_compute"], ["tests/test_x.py", "test_x"]]}],
                "affected_tests": [{"id": "beta-aff", "targets": ["lib/x.py::compute"], "depth": 3,
                                    "expected": ["tests/test_x.py"]}],
            }))

            mock_devmap = self._write_executable(base / "mock_devmap.py", """
import json, os, sys
from pathlib import Path

args = sys.argv[1:]
if "--version" in args:
    print("mock-devmap 0.2.3")
    sys.exit(0)
def answer_impact(target, depth):
    if "src/a.py" in target:
        items = [{"edge_kind": "Calls", "source_file": "src/caller_a.py", "source_symbol": "src/caller_a.py::call_a", "target_symbol": "src/a.py::shared"}]
        if int(depth) >= 2:
            items.append({"edge_kind": "Calls", "source_file": "tests/test_a.py", "source_symbol": "tests/test_a.py::test_a", "target_symbol": "src/caller_a.py::call_a"})
    else:
        items = [{"edge_kind": "Calls", "source_file": "lib/use.py", "source_symbol": "lib/use.py::use_compute", "target_symbol": "lib/x.py::compute"}]
        if int(depth) >= 2:
            items.append({"edge_kind": "Calls", "source_file": "tests/test_x.py", "source_symbol": "tests/test_x.py::test_x", "target_symbol": "lib/use.py::use_compute"})
    return {"items": items, "truncated": False, "hidden": 0, "resolution": "Available"}

def answer_affected(targets):
    test_path = "tests/test_a.py" if any("src/a.py" in t for t in targets) else "tests/test_x.py"
    return {"targets": targets, "tests": {"resolution": "Available", "total": 1, "shown": 1, "hidden": 0, "truncated": False, "items": [{"path": test_path, "depth": 2, "reached_symbols": 1}]}, "blast_radius": {}}

if "paths" in args:
    root = args[args.index("paths") + 1]
    print(json.dumps({"root": root, "db_path": str(Path(root).parent / "devmap.sqlite")}))
elif "build" in args:
    print(json.dumps({"ok": True}))
elif "impact" in args:
    idx = args.index("impact")
    target = args[idx + 1]
    depth = args[args.index("--depth") + 1] if "--depth" in args else "3"
    print(json.dumps(answer_impact(target, depth)))
elif "affected-tests" in args:
    idx = args.index("affected-tests")
    target = args[idx + 1]
    print(json.dumps(answer_affected([target])))
elif "mcp" in args:
    for line in sys.stdin:
        msg = json.loads(line)
        if "id" not in msg:
            continue
        method = msg["method"]
        if method == "initialize":
            res = {"protocolVersion": "2025-11-25", "capabilities": {}}
        elif method == "tools/list":
            res = {"tools": [{"name": "devmap_impact"}, {"name": "devmap_affected_tests"}]}
        elif method == "tools/call":
            name = msg["params"]["name"]
            a = msg["params"]["arguments"]
            payload = answer_impact(a["target"], a.get("depth", 3)) if name == "devmap_impact" else answer_affected(a["targets"])
            res = {"structuredContent": payload}
        else:
            res = {}
        print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": res}), flush=True)
""")

            mock_semgrep = self._write_executable(base / "mock_semgrep.py", """
import json, sys
args = sys.argv[1:]
if "--version" in args:
    print("mock-semgrep 1.0.0")
    sys.exit(0)
pattern = args[args.index("--pattern") + 1]
if "shared" in pattern:
    # Conflates namesake by returning an extra caller to test precision scoring.
    results = [
        {"path": "src/caller_a.py", "extra": {"enclosing_symbol": "call_a"}},
        {"path": "src/caller_b.py", "extra": {"enclosing_symbol": "call_b"}},
    ]
else:
    results = [{"path": "lib/use.py", "extra": {"enclosing_symbol": "use_compute"}}]
print(json.dumps({"results": results, "errors": []}))
""")

            mock_serena = self._write_executable(base / "mock_serena.py", """
import json, sys
if "--version" in sys.argv[1:]:
    print("mock-serena 0.1.0")
    sys.exit(0)
for line in sys.stdin:
    msg = json.loads(line)
    if "id" not in msg:
        continue
    method = msg["method"]
    if method == "initialize":
        res = {"protocolVersion": "2025-11-25", "capabilities": {}}
    elif method == "tools/list":
        res = {"tools": [{"name": "find_referencing_symbols"}]}
    elif method == "tools/call":
        a = msg["params"]["arguments"]
        if a.get("relative_path") == "src/a.py":
            refs = [{"relative_path": "src/caller_a.py", "name_path": "call_a"}]
        else:
            refs = [{"relative_path": "lib/use.py", "name_path": "use_compute"}]
        res = {"structuredContent": {"references": refs, "truncated": False}}
    else:
        res = {}
    print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": res}), flush=True)
""")

            config = {
                "devmap": mock_devmap,
                "semgrep": mock_semgrep,
                "serena": mock_serena,
                "repositories": [
                    {"name": "repo_alpha", "path": str(repo1), "revision": sha1, "ground_truth_pack": str(pack1)},
                    {"name": "repo_beta", "path": str(repo2), "revision": sha2, "ground_truth_pack": str(pack2)},
                ],
            }
            out = base / "out"
            out.mkdir()
            args = argparse.Namespace(repeat=6, seed=20261007, mode="interleaved")
            rc = interleaved_eval(args, config, out, Recorder(out), config_dir=base)
            self.assertEqual(rc, 0)

            report = json.loads((out / "interleaved.json").read_text())
            self.assertEqual(report["arms"], ["devmap", "semgrep", "serena"])
            self.assertIn("codegraph", report["skipped_arms"])
            self.assertIn("cbm", report["skipped_arms"])
            self.assertIn("aider", report["skipped_arms"])
            self.assertIn("scip", report["skipped_arms"])
            self.assertEqual(len(report["repositories"]), 2)

            alpha = report["repositories"][0]
            self.assertEqual(alpha["executed_orders"], alpha["planned_orders"])
            self.assertEqual(alpha["executed_mcp_orders"], alpha["planned_mcp_orders"])
            self.assertEqual(alpha["cli_accuracy"]["devmap"]["references"]["precision"], 1.0)
            self.assertEqual(alpha["cli_accuracy"]["devmap"]["references"]["recall"], 1.0)
            self.assertEqual(alpha["cli_accuracy"]["devmap"]["transitive_impact"]["precision"], 1.0)
            self.assertEqual(alpha["cli_accuracy"]["devmap"]["affected_tests"]["recall"], 1.0)
            # Semgrep returned 1 extra namesake edge on alpha -> precision 0.5, recall 1.0.
            self.assertEqual(alpha["cli_accuracy"]["semgrep"]["references"]["precision"], 0.5)
            self.assertEqual(alpha["cli_accuracy"]["semgrep"]["references"]["recall"], 1.0)
            # Unsupported capabilities are explicitly marked not_measured.
            self.assertEqual(alpha["cli_accuracy"]["semgrep"]["transitive_impact"]["status"], "not_measured")
            self.assertEqual(alpha["cli_accuracy"]["semgrep"]["affected_tests"]["status"], "not_measured")
            self.assertEqual(alpha["mcp_accuracy"]["semgrep"]["references"]["status"], "not_measured")
            # Serena persistent MCP references scored 1.0/1.0; impact/affected not_measured.
            self.assertEqual(alpha["mcp_accuracy"]["serena"]["references"]["precision"], 1.0)
            self.assertEqual(alpha["mcp_accuracy"]["serena"]["references"]["recall"], 1.0)
            self.assertEqual(alpha["mcp_accuracy"]["serena"]["transitive_impact"]["status"], "not_measured")

            summary = report["summary"]
            for key in ("devmap/cli-references", "devmap/cli-transitive_impact", "devmap/cli-affected_tests",
                        "devmap/mcp-references", "devmap/mcp-transitive_impact", "devmap/mcp-affected_tests",
                        "semgrep/cli-references", "serena/mcp-references"):
                self.assertIn(key, summary)
                self.assertGreater(summary[key]["n"], 0)
                self.assertIsNotNone(summary[key]["rel_spread"])

    def test_interleaved_eval_rejects_pack_commit_mismatch(self):
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            repo1 = base / "repo_alpha"
            sha1 = self._make_repo(repo1, {"src/a.py": "def shared(): return 1\n"})
            wrong_sha = ("0" if sha1[0] != "0" else "1") + sha1[1:]
            pack = base / "bad_pack.json"
            pack.write_text(json.dumps({
                "schema_version": 1, "repository": "repo_alpha", "commit_sha": wrong_sha,
                "references": [], "transitive_impact": [], "affected_tests": [],
            }))
            mock_bin = self._write_executable(base / "mock_semgrep.py", 'print(\'{"results":[],"errors":[]}\')')
            config = {
                "semgrep": mock_bin,
                "repositories": [
                    {"name": "repo_alpha", "path": str(repo1), "revision": sha1, "ground_truth_pack": str(pack)},
                ],
            }
            out = base / "out"
            out.mkdir()
            args = argparse.Namespace(repeat=2, seed=1, mode="interleaved")
            with self.assertRaisesRegex(BenchError, "commit SHA mismatch"):
                interleaved_eval(args, config, out, Recorder(out), config_dir=base)

    def test_interleaved_eval_excludes_truncated_responses_from_verified_timings(self):
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            repo1 = base / "repo_alpha"
            sha1 = self._make_repo(repo1, {"src/a.py": "def shared(): return 1\n"})
            pack = base / "pack.json"
            pack.write_text(json.dumps({
                "schema_version": 1, "repository": "repo_alpha", "commit_sha": sha1,
                "references": [{"id": "r1", "symbol": "shared", "qualified_symbol": "src/a.py::shared",
                                "target_file": "src/a.py", "namesake_files": [],
                                "expected": [["src/caller.py", "call"]]}],
                "transitive_impact": [], "affected_tests": [],
            }))
            mock_semgrep = self._write_executable(base / "mock_semgrep.py", """
import json, sys
if "--version" in sys.argv[1:]:
    print("mock-semgrep 1.0.0")
    sys.exit(0)
print(json.dumps({"results": [{"path": "src/caller.py", "extra": {"enclosing_symbol": "call"}}],
                  "errors": [], "truncated": True}))
""")
            config = {
                "semgrep": mock_semgrep,
                "repositories": [
                    {"name": "repo_alpha", "path": str(repo1), "revision": sha1, "ground_truth_pack": str(pack)},
                ],
            }
            out = base / "out"
            out.mkdir()
            args = argparse.Namespace(repeat=2, seed=1, mode="interleaved")
            self.assertEqual(interleaved_eval(args, config, out, Recorder(out), config_dir=base), 0)
            report = json.loads((out / "interleaved.json").read_text())
            cell = report["summary"]["semgrep/cli-references"]
            self.assertEqual(cell["n"], 0)
            self.assertEqual(cell["failed"], 2)
            self.assertIsNone(cell["rel_spread"])
            self.assertEqual(report["repositories"][0]["cli_accuracy"]["semgrep"]["references"]["capped_answers"], 1)


if __name__ == "__main__":
    unittest.main()
