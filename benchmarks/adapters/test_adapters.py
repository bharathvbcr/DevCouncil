#!/usr/bin/env python3
"""Strict contract, fabricated-flag rejection, stateful CBM, and preflight tests for peer adapter plugins."""
from __future__ import annotations

from contextlib import redirect_stdout
import io
import json
from pathlib import Path
import stat
import sys
import tempfile
import unittest

_BENCH_DIR = str(Path(__file__).resolve().parent.parent)
if _BENCH_DIR not in sys.path:
    sys.path.insert(0, _BENCH_DIR)
_ACC_DIR = str(Path(__file__).resolve().parent.parent / "accuracy")
if _ACC_DIR not in sys.path:
    sys.path.insert(0, _ACC_DIR)

from adapters import (
    PeerContext,
    accuracy_registry,
    competition_registry,
    discover_plugins,
    get_plugin,
    run_preflight,
)
from adapters.aider import parse_aider_repo_map
from adapters.codeql import codeql_language, query_file_for
import competition_bench as cb
import run_accuracy as ra


def _write_exec(path: Path, body: str) -> Path:
    path.write_text("#!/usr/bin/env python3\n" + body, encoding="utf-8")
    path.chmod(path.stat().st_mode | stat.S_IEXEC)
    return path


class PluginDiscoveryAndUniformityTests(unittest.TestCase):
    EXPECTED_SHORT = {
        "devmap", "codegraph", "cbm", "gitnexus", "graphify",
        "gortex", "serena", "aider", "scip", "codeql", "semgrep",
    }
    EXPECTED_ACCURACY = {
        "codegraph", "codebase-memory-mcp", "graphify", "gitnexus", "gortex",
        "sourcegraph-scip", "github-codeql", "semgrep", "aider-repo-map", "serena",
    }

    def test_auto_discovery_registers_all_eleven_plugins_in_both_harnesses(self) -> None:
        plugins = discover_plugins(refresh=True)
        self.assertEqual(set(plugins.keys()), self.EXPECTED_SHORT)
        self.assertEqual(set(competition_registry().keys()), self.EXPECTED_SHORT)
        self.assertEqual(set(cb.PEER_REGISTRY.keys()), self.EXPECTED_SHORT)
        self.assertEqual(set(accuracy_registry().keys()), self.EXPECTED_ACCURACY)
        self.assertEqual(set(ra.PEER_ADAPTER_REGISTRY.keys()), self.EXPECTED_ACCURACY)

        # Both harnesses share the exact same plugin instances.
        for acc_name, acc_adapter in ra.PEER_ADAPTER_REGISTRY.items():
            short = acc_adapter.plugin.name
            self.assertIs(cb.PEER_REGISTRY[short].plugin, acc_adapter.plugin, acc_name)

    def test_mcp_capabilities_enabled_for_all_native_mcp_peers(self) -> None:
        for peer in ("devmap", "codegraph", "cbm", "gitnexus", "graphify", "gortex", "serena"):
            plugin = get_plugin(peer)
            caps = plugin.capabilities()
            self.assertTrue(caps.mcp_server, f"{peer} must declare mcp_server=True")
            ctx = PeerContext(binary=f"/usr/bin/{peer}", root=Path("/tmp/r"), state=Path("/tmp/s"), project="p")
            self.assertIsNotNone(plugin.server(ctx), peer)
            self.assertIsNotNone(plugin.search_mcp(ctx, "foo"), peer)
            self.assertIsNotNone(plugin.callers_mcp(ctx, "foo"), peer)


class FabricatedFlagRejectionTests(unittest.TestCase):
    """Reject every previously fabricated CLI flag across all five code_intelligence peers."""

    def test_scip_uses_pinned_per_language_indexers_not_generic_scip_cli(self) -> None:
        plugin = get_plugin("scip")
        root = Path("/tmp/repo")
        state = Path("/tmp/state")

        py_cmd = plugin.build(PeerContext(binary="/bin/scip-python", root=root, state=state, project="p", language="python"))
        self.assertEqual(py_cmd, ["/bin/scip-python", "index", ".", "--output", str(state / "index.scip")])

        go_cmd = plugin.build(PeerContext(binary="/bin/scip-go", root=root, state=state, project="p", language="go"))
        self.assertEqual(go_cmd, ["/bin/scip-go", "--output", str(state / "index.scip")])
        self.assertNotIn("index", go_cmd)

        rs_cmd = plugin.build(PeerContext(binary="/bin/rust-analyzer", root=root, state=state, project="p", language="rust"))
        self.assertEqual(rs_cmd, ["/bin/rust-analyzer", "scip", ".", "--output", str(state / "index.scip")])

        ts_cmd = plugin.build(PeerContext(binary="/bin/scip-typescript", root=root, state=state, project="p", language="typescript"))
        self.assertEqual(ts_cmd, ["/bin/scip-typescript", "index", "--output", str(state / "index.scip")])

        # No fabricated `scip search` or `scip callers` subprocess commands exist.
        ctx = PeerContext(binary="/bin/scip-python", root=root, state=state, project="p", language="python")
        self.assertIsNone(plugin.search(ctx, "foo"))
        self.assertIsNone(plugin.callers(ctx, "foo"))
        self.assertTrue(plugin.has_custom_search_pipeline())
        self.assertTrue(plugin.has_custom_callers_pipeline())

    def test_codeql_requires_language_and_checked_in_ql_plus_bqrs_decode(self) -> None:
        plugin = get_plugin("codeql")
        root = Path("/tmp/repo")
        state = Path("/tmp/state")
        ctx = PeerContext(binary="/bin/codeql", root=root, state=state, project="p", language="python")

        build_cmd = plugin.build(ctx, cold=True)
        self.assertIn("--language=python", build_cmd)
        self.assertEqual(build_cmd[:3], ["/bin/codeql", "database", "create"])

        # Checked-in .ql queries exist for all four core languages.
        for lang in ("python", "go", "javascript-typescript", "rust"):
            for kind in ("definitions", "callers"):
                ql = query_file_for(kind, lang)
                self.assertTrue(ql.is_file(), f"missing {ql}")
                self.assertEqual(ql.suffix, ".ql")

        qrun = plugin.query_run_command(ctx, query_file_for("callers", "python"), state / "out.bqrs").argv
        self.assertNotIn("--symbol", qrun)
        self.assertNotIn("--callers", qrun)
        self.assertNotIn("--format", qrun)
        self.assertTrue(qrun[-1].endswith(".ql"))

        decode = plugin.bqrs_decode_command(ctx, state / "out.bqrs").argv
        self.assertEqual(decode[:3], ["/bin/codeql", "bqrs", "decode"])
        self.assertIn("--format=json", decode)

    def test_semgrep_always_passes_lang_flag_and_language_specific_pattern(self) -> None:
        plugin = get_plugin("semgrep")
        root = Path("/tmp/repo")
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        state = Path(scratch.name)

        for lang, expected_prefix in (
            ("python", "def target("),
            ("go", "func target("),
            ("rust", "fn target("),
            ("typescript", "function target("),
        ):
            ctx = PeerContext(binary="/bin/semgrep", root=root, state=state, project="p", language=lang)
            cmd = plugin.search(ctx, "target")
            self.assertIn("--lang", cmd, lang)
            self.assertEqual(cmd[cmd.index("--lang") + 1], lang)
            pat = cmd[cmd.index("--pattern") + 1]
            self.assertTrue(pat.startswith(expected_prefix), (lang, pat))
            # `func target(...) ...` is a syntax error to Semgrep, and the Rust form matches nothing.
            self.assertTrue(pat.endswith(": ..." if lang == "python" else "{ ... }"), (lang, pat))

            blast_cmd = plugin.blast_pattern_command(ctx, "target").argv
            rule = json.loads(Path(blast_cmd[blast_cmd.index("--config") + 1]).read_text())["rules"][0]
            self.assertEqual(rule["languages"], [lang])
            # A method call is a call too: `x.target()` was missed by `target(...)` alone.
            self.assertEqual([p["pattern"] for p in rule["pattern-either"]], ["target(...)", "$RECEIVER.target(...)"])

    def test_aider_uses_show_repo_map_and_marks_callers_unsupported(self) -> None:
        plugin = get_plugin("aider")
        root = Path("/tmp/repo")
        state = Path("/tmp/state")
        ctx = PeerContext(binary="/bin/aider", root=root, state=state, project="p")

        self.assertIsNone(plugin.build(ctx))
        self.assertFalse(plugin.capabilities().cli_callers)
        self.assertIsNone(plugin.callers(ctx, "target"))

        search_cmd = plugin.search(ctx, "target")
        self.assertIn("--show-repo-map", search_cmd)
        for forbidden in ("--repo-map", "--root", "--query", "--json"):
            self.assertNotIn(forbidden, search_cmd)

        sample_map = "src/service.py:\n⋮...\n│def direct_target():\n⋮...\n"
        self.assertEqual(parse_aider_repo_map(sample_map), {("src/service.py", "direct_target")})

    def test_codeql_go_database_includes_test_files(self) -> None:
        for language, included in (("go", True), ("python", False)):
            ctx = PeerContext(binary="/bin/codeql", root=Path("/r"), state=Path("/s"), project="p", language=language)
            argv = get_plugin("codeql").build_command(ctx).argv
            self.assertEqual("--extractor-option=go.extract_tests=true" in argv, included)

    def test_codeql_maps_all_8_corpus_languages_has_all_packs_and_fails_closed(self) -> None:
        corpus = json.loads(
            (Path(__file__).resolve().parent.parent / "accuracy" / "corpus.json").read_text()
        )
        expected_langs = {
            "rust": ("rust", "rust"),
            "go": ("go", "go"),
            "typescript": ("javascript-typescript", "javascript"),
            "python": ("python", "python"),
            "swift": ("swift", "swift"),
            "kotlin": ("java-kotlin", "java-kotlin"),
            "c": ("cpp", "cpp"),
            "java": ("java-kotlin", "java-kotlin"),
        }
        seen_languages = {r["language"] for r in corpus["repositories"]}
        self.assertEqual(seen_languages, set(expected_langs.keys()))

        for repo_lang, (expected_cql, expected_family) in expected_langs.items():
            ctx = PeerContext(binary="/bin/codeql", root=Path("/r"), state=Path("/s"), project="p", language=repo_lang)
            resolved = codeql_language(ctx)
            self.assertEqual(resolved, expected_cql, repo_lang)
            for kind in ("definitions", "callers", "impact"):
                ql = query_file_for(kind, resolved)
                self.assertTrue(ql.is_file(), f"missing {ql}")
                self.assertEqual(ql.parent.name, expected_family, (repo_lang, kind, ql))
                self.assertTrue((ql.parent / "qlpack.yml").is_file(), f"missing qlpack.yml in {ql.parent}")
                if kind == "impact":
                    text = ql.read_text(encoding="utf-8")
                    self.assertIn("callsWithin3", text, f"impact query missing 3-hop predicate: {ql}")

        # Unknown languages must fail closed rather than silently falling back to python.
        with self.assertRaises(ValueError):
            query_file_for("callers", "cobol")
        with self.assertRaises(ValueError):
            query_file_for("impact", "unknown-lang")
        with self.assertRaises(ValueError):
            codeql_language(PeerContext(binary="/bin/codeql", root=Path("/r"), state=Path("/s"), project="p", language="cobol"))

    def test_codeql_build_command_passes_offline_flags_for_compiled_languages(self) -> None:
        plugin = get_plugin("codeql")
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            state = root / "state"
            for lang, expected_cql in (("java", "java-kotlin"), ("kotlin", "java-kotlin"), ("c", "cpp"), ("cpp", "cpp")):
                ctx = PeerContext(binary="/bin/codeql", root=root, state=state, project="p", language=lang)
                argv = plugin.build_command(ctx).argv
                self.assertIn(f"--language={expected_cql}", argv, lang)
                self.assertIn("--build-mode=none", argv, lang)

            swift_ctx = PeerContext(binary="/bin/codeql", root=root, state=state, project="p", language="swift")
            swift_auto = plugin.build_command(swift_ctx).argv
            self.assertIn("--language=swift", swift_auto)
            self.assertIn("--build-mode=autobuild", swift_auto)

            (root / "Package.swift").write_text("// swift-tools-version:5.9\n")
            swift_pkg = plugin.build_command(swift_ctx).argv
            self.assertIn("--build-mode=manual", swift_pkg)
            self.assertIn("--command=swift build", swift_pkg)

    def test_codeql_callers_pipeline_preserves_1hop_callers_ql(self) -> None:
        plugin = get_plugin("codeql")
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            state = root / "state"
            ctx = PeerContext(binary="/bin/codeql", root=root, state=state, project="p", language="kotlin")
            seen_ql: list[Path] = []

            def fake_run_step(label: str, argv: list[str], cwd: Path, env: dict[str, str]) -> dict[str, object]:
                if label == "codeql-query-callers":
                    seen_ql.append(Path(argv[-1]))
                    return {"ok": True, "wall_ms": 1.0}
                return {
                    "ok": True,
                    "wall_ms": 1.0,
                    "stdout_text": json.dumps({"#select": {"tuples": [["Caller.kt", "fn", "target"]]}}),
                }

            res = plugin.execute_callers_pipeline(ctx, "target", fake_run_step, {})
            self.assertTrue(res["ok"])
            self.assertEqual(len(seen_ql), 1)
            self.assertEqual(seen_ql[0].name, "callers.ql")
            self.assertEqual(seen_ql[0].parent.name, "java-kotlin")

    def test_serena_3hop_bfs_handles_nested_callbacks_and_cycles(self) -> None:
        plugin = get_plugin("serena")
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            state = root / "state"
            state.mkdir()
            fake_serena = _write_exec(
                root / "fake-serena",
                "import json, sys\n"
                "graph = {\n"
                "    ('Mod/target', 'a.py'): {'b.py': {'Function': [{'name_path': 'b_fn/map() callback'}]}},\n"
                "    ('b_fn', 'b.py'): {'c.py': {'Variable': [{'name_path': 'c_fn/tmp'}]}},\n"
                "    ('c_fn', 'c.py'): {'d.py': {'Function': [{'name_path': 'd_fn'}]}, 'b.py': {'Function': [{'name_path': 'b_fn'}]}},\n"
                "    ('d_fn', 'd.py'): {'e.py': {'Function': [{'name_path': 'e_fn'}]}},\n"
                "}\n"
                "for line in sys.stdin:\n"
                "    req = json.loads(line)\n"
                "    if 'id' not in req: continue\n"
                "    m = req['method']\n"
                "    if m == 'initialize': res = {'protocolVersion': '2025-11-25', 'capabilities': {}}\n"
                "    elif m == 'tools/list': res = {'tools': [{'name': 'find_symbol'}, {'name': 'find_referencing_symbols'}]}\n"
                "    elif m == 'tools/call':\n"
                "        name = req['params']['name']\n"
                "        args = req['params']['arguments']\n"
                "        if name == 'find_symbol':\n"
                "            res = {'structuredContent': {'result': json.dumps([{'name_path': 'Mod/target', 'relative_path': 'a.py', 'kind': 'Function'}])}}\n"
                "        else:\n"
                "            res = {'structuredContent': {'result': json.dumps(graph.get((args.get('name_path'), args.get('relative_path')), {}))}}\n"
                "    else: res = {}\n"
                "    print(json.dumps({'jsonrpc': '2.0', 'id': req['id'], 'result': res}), flush=True)\n",
            )
            ctx = PeerContext(binary=str(fake_serena), root=root, state=state, project="p", language="python")
            res = plugin.execute_blast_callers(ctx, "target", "a.py", lambda *a, **kw: None)
            self.assertTrue(res["ok"], res)
            self.assertEqual(res["files"], ["b.py", "c.py", "d.py"])

    def test_impact_names_the_defining_file_and_cbm_owns_its_daemon(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            state = Path(directory)
            ctx = PeerContext(binary="/bin/x", root=state, state=state, project="p", def_file="src/a.py")
            for peer in ("gitnexus", "codegraph"):  # DevMap is given the file too.
                argv = get_plugin(peer).impact_command(ctx, "group").argv
                self.assertEqual(argv[argv.index("--file") + 1], "src/a.py")
            one, two = (get_plugin("cbm").env_overrides(state / name)["CBM_RUNTIME_DIR"] for name in "ab")
            self.assertNotEqual(one, two)

    def test_serena_uses_project_index_and_mcp_not_cli_find_referencing_symbols(self) -> None:
        plugin = get_plugin("serena")
        root = Path("/tmp/repo")
        state = Path("/tmp/state")
        ctx = PeerContext(binary="/bin/serena", root=root, state=state, project="p")

        build_cmd = plugin.build(ctx, cold=True)
        self.assertEqual(build_cmd, ["/bin/serena", "project", "index", str(root), "--language", "python"])
        self.assertIsNone(plugin.callers(ctx, "target"))
        server = plugin.server(ctx)
        self.assertEqual(server[:4], ["/bin/serena", "start-mcp-server", "--project", str(root)])
        # uv would otherwise ask PyPI again from an environment with no network.
        self.assertEqual(plugin.env_overrides(state)["UV_OFFLINE"], "1")
        self.assertEqual(server[server.index("--agent-interface") + 1], "tools")
        self.assertEqual(plugin.search_mcp(ctx, "target").tool, "find_symbol")
        self.assertEqual(plugin.callers_mcp(ctx, "target").tool, "find_referencing_symbols")


class PreflightAndDirectTimingTests(unittest.TestCase):
    def test_preflight_passes_valid_mcp_and_cli_binary_and_fails_on_drift(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            valid_serena = _write_exec(
                root / "serena-good",
                "import json, sys\n"
                "args = sys.argv[1:]\n"
                "if args == ['--version']: print('serena 2.1.0')\n"
                "elif args == ['--help']: print('Commands: project start-mcp-server')\n"
                "elif args == ['project', '--help']: print('Subcommands: index')\n"
                "elif args == ['start-mcp-server', '--help']: print('Options: --project PATH --agent-interface tools')\n"
                "elif args and args[0] == 'start-mcp-server':\n"
                "    for line in sys.stdin:\n"
                "        req = json.loads(line)\n"
                "        if 'id' not in req: continue\n"
                "        m = req['method']\n"
                "        if m == 'initialize': res = {'protocolVersion': '2025-11-25', 'capabilities': {}}\n"
                "        elif m == 'tools/list': res = {'tools': [{'name': 'find_symbol'}, {'name': 'find_referencing_symbols'}]}\n"
                "        else: res = {}\n"
                "        print(json.dumps({'jsonrpc': '2.0', 'id': req['id'], 'result': res}), flush=True)\n"
                "else: sys.exit(1)\n",
            )
            ok_res = run_preflight(get_plugin("serena"), valid_serena)
            self.assertTrue(ok_res.ok, ok_res.errors)
            self.assertEqual(ok_res.version, "serena 2.1.0")

            # Missing subcommand in --help fails fast.
            missing_sub = _write_exec(
                root / "serena-no-project",
                "import sys\n"
                "args = sys.argv[1:]\n"
                "if args == ['--version']: print('serena 3.0.0')\n"
                "elif args == ['--help']: print('Commands: start-mcp-server')\n"
                "else: sys.exit(1)\n",
            )
            sub_res = run_preflight(get_plugin("serena"), missing_sub)
            self.assertFalse(sub_res.ok)
            self.assertTrue(any("project" in e for e in sub_res.errors))

            # Missing MCP tool in tools/list fails fast.
            missing_tool = _write_exec(
                root / "serena-missing-tool",
                "import json, sys\n"
                "args = sys.argv[1:]\n"
                "if args == ['--version']: print('serena 2.1.0')\n"
                "elif args == ['--help']: print('Commands: project start-mcp-server')\n"
                "elif args == ['project', '--help']: print('Subcommands: index')\n"
                "elif args == ['start-mcp-server', '--help']: print('Options: --project PATH --agent-interface tools')\n"
                "elif args and args[0] == 'start-mcp-server':\n"
                "    for line in sys.stdin:\n"
                "        req = json.loads(line)\n"
                "        if 'id' not in req: continue\n"
                "        m = req['method']\n"
                "        if m == 'initialize': res = {'protocolVersion': '2025-11-25', 'capabilities': {}}\n"
                "        elif m == 'tools/list': res = {'tools': [{'name': 'find_symbol'}]}\n"
                "        else: res = {}\n"
                "        print(json.dumps({'jsonrpc': '2.0', 'id': req['id'], 'result': res}), flush=True)\n"
                "else: sys.exit(1)\n",
            )
            tool_res = run_preflight(get_plugin("serena"), missing_tool)
            self.assertFalse(tool_res.ok)
            self.assertTrue(any("find_referencing_symbols" in e for e in tool_res.errors))

    def test_competition_bench_check_adapters_cli_passes_and_fails_fast(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            good_aider = _write_exec(
                root / "aider-good",
                "import sys\n"
                "if sys.argv[1:] == ['--version']: print('aider 0.82.0')\n"
                "elif sys.argv[1:] == ['--help']: print('Usage: aider --show-repo-map')\n"
                "else: sys.exit(1)\n",
            )
            bad_aider = _write_exec(
                root / "aider-bad",
                "import sys\n"
                "if sys.argv[1:] == ['--version']: print('aider 0.99.0')\n"
                "elif sys.argv[1:] == ['--help']: print('Usage: aider --other-flag')\n"
                "else: sys.exit(1)\n",
            )

            cfg_ok = root / "ok.json"
            cfg_ok.write_text(json.dumps({"aider": str(good_aider), "repositories": []}))
            buf_ok = io.StringIO()
            with redirect_stdout(buf_ok):
                rc_ok = cb.main(["--check-adapters", "--config", str(cfg_ok)])
            self.assertEqual(rc_ok, 0)
            self.assertTrue(json.loads(buf_ok.getvalue())["ok"])

            cfg_bad = root / "bad.json"
            cfg_bad.write_text(json.dumps({"aider": str(bad_aider), "repositories": []}))
            buf_bad = io.StringIO()
            with redirect_stdout(buf_bad):
                rc_bad = cb.main(["--check-adapters", "--config", str(cfg_bad)])
            self.assertEqual(rc_bad, 1)
            report = json.loads(buf_bad.getvalue())
            self.assertFalse(report["ok"])
            self.assertIn("--show-repo-map", " ".join(report["adapters"][0]["errors"]))

    def test_competition_bench_times_direct_peer_binaries_without_python_wrapper(self) -> None:
        root = Path("/tmp/demo-repo")
        state = Path("/tmp/demo-state")
        for peer in ("devmap", "codegraph", "cbm", "gitnexus", "graphify", "gortex"):
            bin_path = f"/opt/peers/{peer}-bin"
            adapter = cb.Adapter(peer, bin_path, root, state, "proj")
            self.assertEqual(adapter.build(True)[0], bin_path, peer)
            self.assertEqual(adapter.search("sym")[0], bin_path, peer)
            self.assertEqual(adapter.callers("sym")[0], bin_path, peer)
            server = "/opt/peers/graphify-mcp" if peer == "graphify" else bin_path
            # Gortex needs a shell as its parent; only warm MCP calls are timed.
            self.assertEqual(adapter.server()[3 if peer == "gortex" else 0], server, peer)


if __name__ == "__main__":
    unittest.main()
