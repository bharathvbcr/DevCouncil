import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import {
  DATA_PATH,
  REPO_ROOT,
  findStaleCells,
  validateParityMatrix,
} from "./check-parity-matrix.mjs";
import { validateManifest } from "./gen-benchmark-docs.mjs";
import {
  PINNED_PEERS,
  buildCanonicalManifest,
  normalizeVersion,
  parseCliArgs,
  refreshParityMatrixData,
  renderCompetitionReport,
  runBenchmarkRefresh,
} from "./refresh-parity-matrix.mjs";

const checkedInData = JSON.parse(fs.readFileSync(DATA_PATH, "utf8"));

function makeSampleManifest() {
  return buildCanonicalManifest({
    runId: "20261221-parity-refresh",
    runDate: "2026-12-21",
    title: "DevMap 0.2.5 (schema 45) vs pinned local_graph peers",
    host: "Linux x86_64 test runner",
    repeatCount: 3,
    interleaved: true,
    primaryStatistic: "min",
    rawPaths: ["summary.json", "binaries.json", "measurements.jsonl"],
    tools: {
      devmap: {
        label: "DevMap 0.2.5 (schema 45)",
        version: "devmap 0.2.5 (store schema 45, code graph schema 2, extract schema 143, build abcdef123456)",
        sha256: "a".repeat(64),
        interface: "CLI",
      },
      codegraph: {
        label: "CodeGraph",
        version: "1.6.0",
        sha256: "b".repeat(64),
        interface: "CLI",
      },
      cbm: {
        label: "codebase-memory-mcp",
        version: "0.10.8",
        sha256: "c".repeat(64),
        interface: "CLI (--persistence true)",
      },
      graphify: {
        label: "Graphify",
        version: "0.9.59",
        sha256: "d".repeat(64),
        interface: "CLI (AST-only)",
      },
      gitnexus: {
        label: "GitNexus",
        version: "1.6.9",
        sha256: "e".repeat(64),
        interface: "CLI",
      },
      gortex: {
        label: "Gortex",
        version: "0.64.3",
        sha256: "f".repeat(64),
        interface: "CLI/daemon",
      },
    },
    corpora: [{ name: "DevCouncil", commit: "abcdef12", files: 2150 }],
    metrics: [
      { corpus: "DevCouncil", stage: "cold", tool: "devmap", unit: "s", n: 3, min: 2.1, median: 2.2, max: 2.3, peak_rss_mib: 610, store_mib: 140 },
      { corpus: "DevCouncil", stage: "refresh", tool: "devmap", unit: "s", n: 3, min: 0.08, median: 0.09, max: 0.1, peak_rss_mib: 32, store_mib: null },
      { corpus: "DevCouncil", stage: "edit", tool: "devmap", unit: "s", n: 3, min: 0.55, median: 0.6, max: 0.65, peak_rss_mib: 220, store_mib: null },
      { corpus: "DevCouncil", stage: "query_search", tool: "devmap", unit: "ms", n: 3, min: 45.0, median: 48.0, max: 52.0 },
      { corpus: "DevCouncil", stage: "cold", tool: "codegraph", unit: "s", n: 3, min: 3.1, median: 3.2, max: 3.4, peak_rss_mib: 1200, store_mib: 75 },
      { corpus: "DevCouncil", stage: "refresh", tool: "codegraph", unit: "s", n: 3, min: 0.21, median: 0.22, max: 0.25 },
      { corpus: "DevCouncil", stage: "edit", tool: "codegraph", unit: "s", n: 3, min: 0.49, median: 0.52, max: 0.55 },
      { corpus: "DevCouncil", stage: "query_search", tool: "codegraph", unit: "ms", n: 3, min: 95.0, median: 98.0, max: 102.0 },
      { corpus: "DevCouncil", stage: "cold", tool: "cbm", unit: "s", n: 3, min: 8.5, median: 8.7, max: 9.0, peak_rss_mib: 900, store_mib: 62 },
      { corpus: "DevCouncil", stage: "refresh", tool: "cbm", unit: "s", n: 3, min: 4.5, median: 4.7, max: 4.9 },
      { corpus: "DevCouncil", stage: "edit", tool: "cbm", unit: "s", n: 3, min: 7.2, median: 7.4, max: 7.8 },
      { corpus: "DevCouncil", stage: "query_search", tool: "cbm", unit: "ms", n: 3, min: 2100.0, median: 2150.0, max: 2200.0 },
      { corpus: "DevCouncil", stage: "cold", tool: "graphify", unit: "s", n: 3, min: 12.1, median: 12.4, max: 12.9, peak_rss_mib: 1800, store_mib: 51 },
      { corpus: "DevCouncil", stage: "refresh", tool: "graphify", unit: "s", n: 3, min: 4.1, median: 4.3, max: 4.5 },
      { corpus: "DevCouncil", stage: "edit", tool: "graphify", unit: "s", n: 3, min: 4.2, median: 4.4, max: 4.6 },
      { corpus: "DevCouncil", stage: "query_search", tool: "graphify", unit: "ms", n: 3, min: 480.0, median: 500.0, max: 520.0 },
      { corpus: "DevCouncil", stage: "cold", tool: "gitnexus", unit: "s", n: 3, min: 25.0, median: 26.0, max: 27.0, peak_rss_mib: 2200, store_mib: 410 },
      { corpus: "DevCouncil", stage: "refresh", tool: "gitnexus", unit: "s", n: 3, min: 0.7, median: 0.75, max: 0.8 },
      { corpus: "DevCouncil", stage: "edit", tool: "gitnexus", unit: "s", n: 3, min: 24.0, median: 25.0, max: 26.0 },
      { corpus: "DevCouncil", stage: "query_search", tool: "gitnexus", unit: "ms", n: 3, min: 710.0, median: 730.0, max: 750.0 },
      { corpus: "DevCouncil", stage: "cold", tool: "gortex", unit: "s", n: 3, min: 15.0, median: 15.5, max: 16.0, peak_rss_mib: 1400, store_mib: 350 },
      { corpus: "DevCouncil", stage: "refresh", tool: "gortex", unit: "s", n: 3, min: 1.2, median: 1.3, max: 1.4 },
      { corpus: "DevCouncil", stage: "edit", tool: "gortex", unit: "s", n: 3, min: 1.5, median: 1.6, max: 1.7 },
      { corpus: "DevCouncil", stage: "query_search", tool: "gortex", unit: "ms", n: 3, min: 85.0, median: 90.0, max: 95.0 },
    ],
    accuracy: {
      codegraph: { defs_passed: 5, defs_total: 5, edit_passed: 3, edit_total: 3, languages: ["Rust", "Go", "TypeScript", "Python"] },
      cbm: { defs_passed: 5, defs_total: 5, edit_passed: 3, edit_total: 3, languages: ["Rust", "Go", "TypeScript", "Python"] },
      graphify: { defs_passed: 5, defs_total: 5, edit_passed: 3, edit_total: 3, languages: ["Rust", "Go", "TypeScript", "Python"] },
      gitnexus: { defs_passed: 5, defs_total: 5, edit_passed: 3, edit_total: 3, languages: ["Rust", "Go", "TypeScript", "Python"] },
      gortex: { defs_passed: 5, defs_total: 5, edit_passed: 3, edit_total: 3, languages: ["Rust", "Go", "TypeScript", "Python"] },
    },
  });
}

test("PINNED_PEERS defines all 5 local_graph peers with valid SHA-256 digests", () => {
  const expectedPeers = ["codegraph", "codebase-memory-mcp", "graphify", "gitnexus", "gortex"];
  assert.deepEqual(Object.keys(PINNED_PEERS), expectedPeers);
  for (const [id, spec] of Object.entries(PINNED_PEERS)) {
    assert.ok(spec.version, `${id} missing version`);
    assert.ok(spec.url && spec.url.startsWith("https://"), `${id} missing https url`);
    assert.match(spec.sha256, /^[0-9a-f]{64}$/, `${id} sha256 must be 64-char hex`);
  }
});

test("normalizeVersion extracts clean version tokens from CLI banners", () => {
  assert.equal(normalizeVersion("devmap 0.2.5 (store schema 45, build abc1234)"), "0.2.5");
  assert.equal(normalizeVersion("v1.6.0"), "1.6.0");
  assert.equal(normalizeVersion("0.64.3"), "0.64.3");
});

const RUN_DIR = "benchmarks/results/competition/20270101-parity-refresh";
const RUN_REF = `${RUN_DIR}/summary.json`;
const GATED_REF = "benchmarks/results/competition/20261221-sixtool/summary.json";
const EARLIER_REFRESH_REF = "benchmarks/results/competition/20261221-parity-refresh/summary.json";
const PEERS = ["codegraph", "codebase-memory-mcp", "graphify", "gitnexus", "gortex"];
const MEASURED = ["index_build_incremental_time", "query_latency", "store_size", "install_footprint"];

const cellOf = (doc, tool, dimension) =>
  doc.cells.find((c) => c.tool_id === tool && c.dimension_id === dimension);

/** The checked-in matrix with some cells replaced, so no live figure is pinned here. */
function matrixWith(cells) {
  const doc = structuredClone(checkedInData);
  for (const cell of cells) {
    const at = doc.cells.findIndex(
      (c) => c.tool_id === cell.tool_id && c.dimension_id === cell.dimension_id
    );
    assert.ok(at >= 0, `${cell.tool_id} ${cell.dimension_id} is no cell of the matrix`);
    doc.cells[at] = cell;
  }
  return doc;
}

function measuredCell(tool, dimension, manifestRef, summary) {
  return {
    tool_id: tool,
    dimension_id: dimension,
    status: "verified",
    summary,
    pinned_version: "0.0.1",
    verified_date: "2026-12-21",
    source_type: "reproduced_run",
    source_ref: manifestRef.replace("summary.json", "REPORT.md"),
    manifest_ref: manifestRef,
  };
}

function refresh(currentData, { manifest = makeSampleManifest(), onKept } = {}) {
  return refreshParityMatrixData(currentData, {
    competitionManifest: { ...manifest, run_date: "2027-01-01" },
    competitionRunDirRel: RUN_DIR,
    schemas: { devmapStoreCurrent: 48, devmapStoreMinReader: 30 },
    mcpToolCount: 39,
    mcpCoreToolCount: 11,
    updatedDate: "2027-01-01",
    onKept,
  });
}

test("a refresh leaves every cell alone that it did not measure", () => {
  const before = structuredClone(checkedInData);
  const after = refresh(before);
  const untouched = (doc) =>
    doc.cells.filter(
      (c) =>
        !MEASURED.includes(c.dimension_id) &&
        !(c.tool_id === "devmap" && c.dimension_id === "mcp_tool_coverage")
    );
  assert.ok(untouched(before).length > 0);
  assert.deepEqual(untouched(after), untouched(before));
});

test("a refresh keeps a peer figure from another run, and reports it", () => {
  const cells = PEERS.flatMap((peer) =>
    MEASURED.map((d) => measuredCell(peer, d, GATED_REF, "gated figure"))
  );
  const kept = [];
  const after = refresh(matrixWith(cells), { onKept: (cell) => kept.push(cell) });
  for (const cell of cells) {
    assert.deepEqual(cellOf(after, cell.tool_id, cell.dimension_id), cell);
  }
  assert.deepEqual(
    kept.filter((c) => c.tool_id !== "devmap").map((c) => `${c.tool_id} ${c.dimension_id}`).sort(),
    cells.map((c) => `${c.tool_id} ${c.dimension_id}`).sort()
  );
});

test("a refresh renews figures of an earlier refresh and fills unverified cells", () => {
  const cells = MEASURED.map((d) => measuredCell("codegraph", d, EARLIER_REFRESH_REF, "old figure"));
  cells.push({
    tool_id: "gortex",
    dimension_id: "query_latency",
    status: "unverified",
    verification_path: "competition_bench",
    blocker_reason: "never measured",
  });
  const after = refresh(matrixWith(cells));
  for (const { tool_id, dimension_id } of cells) {
    const cell = cellOf(after, tool_id, dimension_id);
    assert.equal(cell.status, "verified");
    assert.equal(cell.manifest_ref, RUN_REF);
    assert.equal(cell.verified_date, "2027-01-01");
    assert.equal(cell.blocker_reason, undefined);
    assert.equal(cell.verification_path, undefined);
  }
});

test("an unverified cell stays unverified when a check of that tool failed", () => {
  const cell = {
    tool_id: "gortex",
    dimension_id: "query_latency",
    status: "unverified",
    verification_path: "competition_bench",
    blocker_reason: "never measured",
  };
  const manifest = makeSampleManifest();
  manifest.accuracy.gortex.defs_passed = 4;
  const after = refresh(matrixWith([cell]), { manifest });
  assert.deepEqual(cellOf(after, "gortex", "query_latency"), cell);
});

test("a DevMap figure of another run is replaced only when its store schema is outdated", () => {
  const cells = [
    measuredCell("devmap", "index_build_incremental_time", GATED_REF, "1.96 s cold (schema 45, 73 files)"),
    measuredCell("devmap", "query_latency", GATED_REF, "56.8 ms (schema 48)"),
    measuredCell("devmap", "store_size", GATED_REF, "18 MiB"),
  ];
  const after = refresh(matrixWith(cells));
  const build = cellOf(after, "devmap", "index_build_incremental_time");
  assert.equal(build.manifest_ref, RUN_REF);
  assert.match(build.summary, /schema 48, 2,150 files/);
  assert.deepEqual(cellOf(after, "devmap", "query_latency"), cells[1]);
  assert.deepEqual(cellOf(after, "devmap", "store_size"), cells[2]);
});

test("each stage names its own number of rounds", () => {
  const manifest = makeSampleManifest();
  for (const m of manifest.metrics) {
    if (m.tool === "devmap") m.n = m.stage === "cold" ? 5 : 10;
  }
  const after = refresh(
    matrixWith([measuredCell("devmap", "index_build_incremental_time", EARLIER_REFRESH_REF, "old")]),
    { manifest }
  );
  assert.match(
    cellOf(after, "devmap", "index_build_incremental_time").summary,
    /^2\.10 s cold \(min of 5\), 0\.08 s undo of an edit \(min of 10\), 0\.55 s 1-file edit \(min of 10\) on DevCouncil/
  );
});

test("a DevMap figure says when the peers beside it come from other runs", () => {
  const row = (peerRef) => [
    measuredCell("devmap", "store_size", EARLIER_REFRESH_REF, "old"),
    ...PEERS.map((peer) => measuredCell(peer, "store_size", peerRef, "old")),
    // A refresh does not measure these, so a figure of theirs is always from another run.
    ...checkedInData.tools
      .filter((tool) => tool.category === "competitor" && !PEERS.includes(tool.id))
      .map((tool) => ({ tool_id: tool.id, dimension_id: "store_size", status: "unverified" })),
  ];
  const note = /peer figures in this row are from other runs$/;
  assert.match(cellOf(refresh(matrixWith(row(GATED_REF))), "devmap", "store_size").summary, note);
  assert.doesNotMatch(
    cellOf(refresh(matrixWith(row(EARLIER_REFRESH_REF))), "devmap", "store_size").summary,
    note
  );
});

test("a DevMap figure names every peer that beat it in the same run", () => {
  const cells = MEASURED.map((d) => measuredCell("devmap", d, EARLIER_REFRESH_REF, "old"));
  const after = refresh(matrixWith(cells));
  // In the sample run only CodeGraph is faster, at an edit, and three peers have
  // a smaller store than DevMap's 140 MiB.
  assert.match(
    cellOf(after, "devmap", "index_build_incremental_time").summary,
    /; ahead of DevMap in this run: CodeGraph 0\.49 s 1-file edit(;|$)/
  );
  assert.match(
    cellOf(after, "devmap", "store_size").summary,
    /; ahead of DevMap in this run: Graphify 51 MiB, codebase-memory-mcp 62 MiB, CodeGraph 75 MiB(;|$)/
  );
  assert.doesNotMatch(cellOf(after, "devmap", "query_latency").summary, /ahead of DevMap/);
  assert.doesNotMatch(cellOf(after, "devmap", "install_footprint").summary, /ahead of DevMap/);
});

test("a refreshed matrix is valid and carries the live tool count", () => {
  const after = refresh(checkedInData);
  assert.equal(after.updated_date, "2027-01-01");
  assert.match(cellOf(after, "devmap", "mcp_tool_coverage").summary, /^39 native MCP tools/);
  // The default is the smaller set, and the cell must not read as if it were all.
  assert.match(
    cellOf(after, "devmap", "mcp_tool_coverage").summary,
    /11 of them in the core set; `devmap mcp` serves the core set by default and all 39 with `--tools all`$/
  );
  assert.equal(findStaleCells(after, { maxAgeDays: 90, asOfDate: "2027-01-01" }).length, 0);
  // Without repoRoot, because the run directory of the sample does not exist.
  const errors = validateParityMatrix(after, {
    repoRoot: null,
    failOnStale: true,
    maxAgeDays: 90,
    asOfDate: "2027-01-01",
  });
  assert.deepEqual(errors, []);
});

test("renderCompetitionReport outputs reproducible markdown with binary digests and metrics", () => {
  const manifest = makeSampleManifest();
  const report = renderCompetitionReport(manifest);
  assert.ok(report.includes("# DevMap Parity Refresh Benchmark Run (`20261221-parity-refresh`)"));
  assert.ok(report.includes("CodeGraph"));
  assert.ok(report.includes("codebase-memory-mcp"));
  assert.ok(report.includes("Graphify"));
  assert.ok(report.includes("GitNexus"));
  assert.ok(report.includes("Gortex"));
  assert.ok(report.includes("a".repeat(64)));
});

test("parseCliArgs defaults singleSession to true and supports --pairwise-sessions", () => {
  assert.equal(parseCliArgs([]).singleSession, true);
  assert.equal(parseCliArgs(["--run-bench"]).singleSession, true);
  assert.equal(parseCliArgs(["--pairwise-sessions"]).singleSession, false);
  assert.equal(parseCliArgs(["--no-single-session"]).singleSession, false);
  assert.equal(parseCliArgs(["--pairwise-sessions", "--single-session"]).singleSession, true);
});

function makeStubBenchFixture() {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "refresh-parity-bench-"));
  const corpusDir = path.join(tmpDir, "corpus");
  fs.mkdirSync(corpusDir, { recursive: true });
  fs.writeFileSync(path.join(corpusDir, "app.py"), "def hello():\n    return 1\n", "utf8");
  execFileSync("git", ["init", "-q"], { cwd: corpusDir });
  execFileSync("git", ["config", "user.email", "test@example.com"], { cwd: corpusDir });
  execFileSync("git", ["config", "user.name", "Test"], { cwd: corpusDir });
  execFileSync("git", ["add", "app.py"], { cwd: corpusDir });
  execFileSync("git", ["commit", "-q", "-m", "init"], { cwd: corpusDir });

  const devmapBin = path.join(tmpDir, "stub-devmap");
  fs.writeFileSync(
    devmapBin,
    [
      "#!/usr/bin/env python3",
      "import json, pathlib, sys",
      "args = sys.argv[1:]",
      "if '--version' in args:",
      "    print('devmap 0.2.5 (store schema 49)')",
      "elif 'paths' in args:",
      "    r = args[-1]",
      "    print(json.dumps({'root': r, 'db_path': str(pathlib.Path(r).parent / 'devmap.sqlite')}))",
      "elif 'build' in args:",
      "    print(json.dumps({'ok': True}))",
      "elif 'search' in args:",
      "    q = args[args.index('search') + 1]",
      "    p = pathlib.Path('gt_python/m0.py')",
      "    items = [{'file_path': 'gt_python/m0.py', 'symbol_name': q}] if p.exists() and q in p.read_text() else []",
      "    print(json.dumps({'items': items, 'truncated': False, 'resolution': 'Available', 'total': len(items), 'shown': len(items), 'hidden': 0}))",
      "",
    ].join("\n"),
    { mode: 0o755 }
  );

  const gitnexusBin = path.join(tmpDir, "stub-gitnexus");
  fs.writeFileSync(
    gitnexusBin,
    [
      "#!/usr/bin/env python3",
      "import json, pathlib, sys",
      "args = sys.argv[1:]",
      "if '--version' in args:",
      "    print('1.6.9')",
      "elif 'analyze' in args:",
      "    print(json.dumps({'ok': True}))",
      "elif 'context' in args:",
      "    q = args[args.index('context') + 1]",
      "    p = pathlib.Path('gt_python/m0.py')",
      "    if p.exists() and q in p.read_text():",
      "        print(json.dumps({'status': 'found', 'symbol': {'filePath': 'gt_python/m0.py', 'name': q}}))",
      "    else:",
      "        print(json.dumps({'status': 'not_found'}))",
      "",
    ].join("\n"),
    { mode: 0o755 }
  );

  const codegraphBin = path.join(tmpDir, "stub-codegraph");
  fs.writeFileSync(
    codegraphBin,
    [
      "#!/usr/bin/env python3",
      "import json, pathlib, sys",
      "args = sys.argv[1:]",
      "if '--version' in args:",
      "    print('1.6.0')",
      "elif 'init' in args or 'index' in args:",
      "    print(json.dumps({'ok': True}))",
      "elif 'query' in args:",
      "    q = args[args.index('query') + 1]",
      "    p = pathlib.Path('gt_python/m0.py')",
      "    rows = [{'filePath': 'gt_python/m0.py', 'name': q}] if p.exists() and q in p.read_text() else []",
      "    print(json.dumps({'results': rows, 'total': len(rows)}))",
      "",
    ].join("\n"),
    { mode: 0o755 }
  );

  return { tmpDir, corpusDir, devmapBin, gitnexusBin, codegraphBin };
}

test("runBenchmarkRefresh defaults to single-session balanced execution with load_gate.sessions === 1", () => {
  const { tmpDir, corpusDir, devmapBin, gitnexusBin, codegraphBin } = makeStubBenchFixture();
  try {
    const outDir = path.join(tmpDir, "20270102-parity-refresh");
    const manifest = runBenchmarkRefresh({
      repoRoot: REPO_ROOT,
      devmapBin,
      peerBins: { gitnexus: gitnexusBin, codegraph: codegraphBin },
      outDir,
      repeat: 2,
      aaRounds: 2,
      maxLoad: 100.0,
      runDate: "2027-01-02",
      corpusDir,
      corpusName: "DemoCorpus",
    });

    assert.equal(manifest.load_gate.sessions, 1);
    assert.equal(manifest.repeat_count, 3);
    assert.deepEqual(Object.keys(manifest.tools).sort(), ["codegraph", "devmap", "gitnexus"]);
    assert.ok(fs.existsSync(path.join(outDir, "summary.json")));
    assert.doesNotThrow(() => validateManifest(manifest, "single-session", { strict: true }));

    for (const stage of ["cold", "refresh", "edit", "query_search"]) {
      const stageRows = manifest.metrics.filter((m) => m.stage === stage);
      assert.equal(stageRows.length, 3, `expected 3 tools for stage ${stage}`);
      const counts = new Set(stageRows.map((m) => m.n));
      assert.equal(counts.size, 1, `expected balanced n for ${stage}, got ${stageRows.map((m) => `${m.tool}:${m.n}`)}`);
      assert.ok(stageRows[0].n >= 3, `expected n >= 3 for ${stage}, got ${stageRows[0].n}`);
    }
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});

test("runBenchmarkRefresh with singleSession: false emits isolated per-session manifests without pooling", () => {
  const { tmpDir, corpusDir, devmapBin, gitnexusBin, codegraphBin } = makeStubBenchFixture();
  try {
    const outDir = path.join(tmpDir, "20270102-isolated");
    const result = runBenchmarkRefresh({
      repoRoot: REPO_ROOT,
      devmapBin,
      peerBins: { gitnexus: gitnexusBin, codegraph: codegraphBin },
      outDir,
      repeat: 2,
      aaRounds: 2,
      maxLoad: 100.0,
      runDate: "2027-01-02",
      corpusDir,
      corpusName: "DemoCorpus",
      singleSession: false,
    });

    assert.equal(result.isolated_sessions, true);
    assert.equal(result.sessions.length, 2);
    // Must NEVER emit a pooled top-level summary.json
    assert.equal(fs.existsSync(path.join(outDir, "summary.json")), false);
    assert.equal(fs.existsSync(path.join(outDir, "sessions.json")), true);

    const sessionIds = new Set(result.sessions.map((s) => s.session_id));
    assert.equal(sessionIds.size, 2, "each isolated session must have a distinct session_id");

    for (const peer of ["gitnexus", "codegraph"]) {
      const subSummaryPath = path.join(outDir, peer, "summary.json");
      assert.equal(fs.existsSync(subSummaryPath), true, `missing ${subSummaryPath}`);
      const subManifest = JSON.parse(fs.readFileSync(subSummaryPath, "utf8"));
      assert.equal(subManifest.load_gate.sessions, 1);
      assert.deepEqual(Object.keys(subManifest.tools).sort(), [peer, "devmap"].sort());
      assert.doesNotThrow(() => validateManifest(subManifest, peer, { strict: true }));
    }
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});
