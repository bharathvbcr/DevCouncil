import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import test from "node:test";
import {
  DATA_PATH,
  REPO_ROOT,
  findStaleCells,
  validateParityMatrix,
} from "./check-parity-matrix.mjs";
import {
  PINNED_PEERS,
  buildCanonicalManifest,
  buildPeerStagesConfig,
  detectCorpusProbe,
  normalizePeerStagesRun,
  normalizeVersion,
  refreshParityMatrixData,
  renderCompetitionReport,
} from "./refresh-parity-matrix.mjs";
import { validateManifest } from "./gen-benchmark-docs.mjs";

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

test("PINNED_PEERS defines all 5 local_graph peers at current versions with valid SHA-256 digests", () => {
  const expectedVersions = {
    codegraph: "1.6.7",
    "codebase-memory-mcp": "0.13.0",
    graphify: "0.9.133",
    gitnexus: "1.6.12",
    gortex: "0.64.14",
  };
  assert.deepEqual(Object.keys(PINNED_PEERS), Object.keys(expectedVersions));
  for (const [id, spec] of Object.entries(PINNED_PEERS)) {
    assert.equal(spec.version, expectedVersions[id], `${id} version mismatch`);
    assert.ok(spec.url && spec.url.startsWith("https://"), `${id} missing https url`);
    assert.match(spec.sha256, /^[0-9a-f]{64}$/, `${id} sha256 must be 64-char hex`);
  }
});

test("refresh-parity-matrix.mjs delegates to peer_stages.py without Gortex wrapper or host home cache reads", () => {
  const src = fs.readFileSync(path.join(REPO_ROOT, "scripts", "refresh-parity-matrix.mjs"), "utf8");
  assert.ok(src.includes("peer_stages.py"), "expected delegation to benchmarks/peer_stages.py");
  assert.ok(!src.includes("os.homedir()"), "must not read host home directory");
  assert.ok(!src.includes("daemon start --detach"), "must not inject Gortex daemon-start wrapper");
  assert.ok(!src.includes('"daemon", "stop"'), "must not run global gortex daemon stop");
  assert.ok(!src.includes("measureColdPeakRssMib"), "legacy measureColdPeakRssMib must be removed");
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
    /^2\.10 s cold \(min of 5\), 0\.08 s unchanged refresh \(min of 10\), 0\.55 s 1-file edit \(min of 10\) on DevCouncil/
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
  assert.ok(report.includes("| Corpus | Tool | Cold Build | Unchanged Refresh | 1-File Edit | Query Search | Store (MiB) | Peak RSS (MiB) |"));
  assert.ok(!report.includes("Undo of an Edit"));
  assert.ok(report.includes("CodeGraph"));
  assert.ok(report.includes("codebase-memory-mcp"));
  assert.ok(report.includes("Graphify"));
  assert.ok(report.includes("GitNexus"));
  assert.ok(report.includes("Gortex"));
  assert.ok(report.includes("a".repeat(64)));
});

test("detectCorpusProbe and buildPeerStagesConfig build a valid peer_stages.py config for DevCouncil", () => {
  const probe = detectCorpusProbe(REPO_ROOT, [
    "rust/dc-compat/src/lib.rs",
    "rust/dc-compat/src/main.rs",
  ]);
  assert.equal(probe.language, "rust");
  assert.equal(probe.query_file, "rust/dc-compat/src/lib.rs");
  assert.equal(probe.query_symbol, "manifest_digest");
  assert.equal(probe.probe_file, "rust/dc-compat/src/main.rs");
  assert.deepEqual(probe.query_callers, [["rust/dc-compat/src/main.rs", "run"]]);

  const cfg = buildPeerStagesConfig({
    devmapBin: "/tmp/bin/devmap",
    devmapVersion: "devmap 0.2.5 (store schema 48, build abcdef12)",
    devmapStoreSchema: 48,
    peerBins: {
      codegraph: "/tmp/peers/codegraph",
      cbm: "/tmp/peers/codebase-memory-mcp",
      graphify: "/tmp/peers/graphify",
      gitnexus: "/tmp/peers/gitnexus",
      gortex: "/tmp/peers/gortex",
    },
    corpusName: "DevCouncil",
    targetRepoPath: REPO_ROOT,
    targetRev: "deadbeef".repeat(5),
    trackedFiles: 2150,
    corpusProbe: probe,
  });

  assert.deepEqual(Object.keys(cfg.tools), ["devmap", "codegraph", "cbm", "graphify", "gitnexus", "gortex"]);
  assert.equal(cfg.tools.devmap.label, "DevMap 0.2.5 (schema 48)");
  assert.equal(cfg.tools.cbm.version, "0.13.0");
  assert.equal(cfg.tools.gortex.version, "0.64.14");
  assert.equal(cfg.tools.gortex.interface, "CLI + MCP, resident daemon");
  assert.equal(cfg.repositories.length, 1);
  assert.equal(cfg.repositories[0].name, "DevCouncil");
  assert.equal(cfg.repositories[0].language, "rust");
  assert.equal(cfg.repositories[0].query_symbol, "manifest_digest");
  assert.equal(cfg.repositories[0].probe_file, "rust/dc-compat/src/main.rs");
});

test("normalizePeerStagesRun preserves cbm/gortex peak RSS, unchanged refresh, and derived languages on failed checks", () => {
  const peerSummary = {
    schema_version: 1,
    run_id: "20270102-parity-refresh",
    run_date: "2027-01-02",
    session_id: "20270102-parity-refresh",
    title: "DevMap 0.2.5 (schema 48) vs pinned local_graph peers",
    report_path: "REPORT.md",
    raw_paths: ["provenance.json", "samples.json"],
    host: "Linux 6.18 x86_64, 4 cores, 15.7 GiB RAM",
    repeat_count: 2,
    interleaved: true,
    primary_statistic: "min",
    tools: {
      devmap: { label: "DevMap 0.2.5 (schema 48)", version: "0.2.5", interface: "CLI + MCP", sha256: "a".repeat(64) },
      cbm: { label: "codebase-memory-mcp", version: "0.13.0", interface: "CLI + MCP, resident daemon", sha256: "b".repeat(64) },
      gortex: { label: "Gortex", version: "0.64.14", interface: "CLI + MCP, resident daemon", sha256: "c".repeat(64) },
      gitnexus: { label: "GitNexus", version: "1.6.12", interface: "CLI + MCP", sha256: "d".repeat(64) },
    },
    corpora: [{ name: "DevCouncil", commit: "abcdef12", files: 2150 }],
    metrics: [
      { corpus: "DevCouncil", stage: "cold", tool: "devmap", unit: "s", n: 2, min: 1.5, median: 1.6, max: 1.7, peak_rss_mib: 197.1, store_mib: 16.62 },
      { corpus: "DevCouncil", stage: "refresh", tool: "devmap", unit: "s", n: 2, min: 0.04, median: 0.05, max: 0.06 },
      { corpus: "DevCouncil", stage: "edit", tool: "devmap", unit: "ms", n: 2, min: 280.0, median: 290.0, max: 300.0 },
      { corpus: "DevCouncil", stage: "query_search", tool: "devmap", unit: "ms", n: 2, min: 34.0, median: 35.0, max: 36.0 },
      { corpus: "DevCouncil", stage: "cold", tool: "cbm", unit: "s", n: 2, min: 3.1, median: 3.2, max: 3.3, peak_rss_mib: 188.5, store_mib: 26.62 },
      { corpus: "DevCouncil", stage: "refresh", tool: "cbm", unit: "s", n: 2, min: 1.4, median: 1.45, max: 1.5 },
      { corpus: "DevCouncil", stage: "edit", tool: "cbm", unit: "ms", n: 2, min: 2430.0, median: 2500.0, max: 2570.0 },
      { corpus: "DevCouncil", stage: "query_search", tool: "cbm", unit: "ms", n: 2, min: 682.0, median: 685.0, max: 688.0 },
      { corpus: "DevCouncil", stage: "cold", tool: "gortex", unit: "s", n: 2, min: 7.4, median: 7.8, max: 8.2, peak_rss_mib: 805.1, store_mib: 105.74 },
      { corpus: "DevCouncil", stage: "refresh", tool: "gortex", unit: "s", n: 2, min: 0.12, median: 0.13, max: 0.14 },
      { corpus: "DevCouncil", stage: "restore", tool: "gortex", unit: "s", n: 2, min: 0.99, median: 1.0, max: 1.01 },
      { corpus: "DevCouncil", stage: "edit", tool: "gortex", unit: "ms", n: 2, min: 392.0, median: 400.0, max: 408.0 },
      { corpus: "DevCouncil", stage: "query_search", tool: "gortex", unit: "ms", n: 2, min: 180.0, median: 190.0, max: 200.0 },
    ],
    notes: ["Executed via benchmarks/peer_stages.py."],
  };

  const samples = [
    { repo: "DevCouncil", tool: "devmap", rep: 0, stage: "query_search", wall_ms: 34, verified: true },
    { repo: "DevCouncil", tool: "devmap", rep: 1, stage: "query_search", wall_ms: 36, verified: true },
    { repo: "DevCouncil", tool: "devmap", rep: 0, stage: "edit", wall_ms: 280, verified: true },
    { repo: "DevCouncil", tool: "devmap", rep: 1, stage: "edit", wall_ms: 300, verified: true },
    { repo: "DevCouncil", tool: "cbm", rep: 0, stage: "query_search", wall_ms: 682, verified: true },
    { repo: "DevCouncil", tool: "cbm", rep: 1, stage: "query_search", wall_ms: 688, verified: true },
    { repo: "DevCouncil", tool: "cbm", rep: 0, stage: "edit", wall_ms: 2430, verified: true },
    { repo: "DevCouncil", tool: "cbm", rep: 1, stage: "edit", wall_ms: 2570, verified: true },
    { repo: "DevCouncil", tool: "gortex", rep: 0, stage: "query_search", wall_ms: 180, verified: true },
    { repo: "DevCouncil", tool: "gortex", rep: 1, stage: "query_search", wall_ms: 200, verified: true },
    { repo: "DevCouncil", tool: "gortex", rep: 0, stage: "edit", wall_ms: 392, verified: true },
    { repo: "DevCouncil", tool: "gortex", rep: 1, stage: "edit", wall_ms: 408, verified: true },
    { repo: "DevCouncil", tool: "gitnexus", rep: 0, stage: "cold", wall_ms: 180000, verified: false, error: "timeout" },
    { repo: "DevCouncil", tool: "gitnexus", rep: 1, stage: "cold", wall_ms: 180000, verified: false, error: "timeout" },
  ];

  const provenance = {
    binaries: {
      gortex: { "*": { version: "gortex v0.64.14+9c9e5c224", sha256: "c".repeat(64) } },
    },
  };

  const unverified = [
    { corpus: "DevCouncil", stage: "cold", tool: "gitnexus", verified_reps: 0, reps: 2, status: "unverified", reason: "timeout" },
  ];

  const manifest = normalizePeerStagesRun({
    runId: "20270102-parity-refresh",
    runDate: "2027-01-02",
    peerSummary,
    samples,
    provenance,
    unverified,
    corpusLanguages: { DevCouncil: "rust" },
  });

  assert.doesNotThrow(() => validateManifest(manifest, "20270102-parity-refresh"));
  assert.equal(manifest.tools.gortex.version, "gortex v0.64.14+9c9e5c224");

  const cbmCold = manifest.metrics.find((m) => m.tool === "cbm" && m.stage === "cold");
  const gortexCold = manifest.metrics.find((m) => m.tool === "gortex" && m.stage === "cold");
  assert.equal(cbmCold?.peak_rss_mib, 188.5);
  assert.equal(gortexCold?.peak_rss_mib, 805.1);
  assert.equal(gortexCold?.store_mib, 105.74);

  // restore must be excluded and edit converted to seconds
  assert.equal(manifest.metrics.some((m) => m.stage === "restore"), false);
  const gortexEdit = manifest.metrics.find((m) => m.tool === "gortex" && m.stage === "edit");
  assert.equal(gortexEdit?.unit, "s");
  assert.equal(gortexEdit?.min, 0.392);

  // Derived accuracy and language coverage
  assert.deepEqual(manifest.accuracy.cbm, {
    defs_passed: 2,
    defs_total: 2,
    edit_passed: 2,
    edit_total: 2,
    languages: ["Rust"],
  });
  assert.deepEqual(manifest.accuracy.gitnexus, {
    defs_passed: 0,
    defs_total: 0,
    edit_passed: 0,
    edit_total: 0,
    languages: [],
  });

  const report = renderCompetitionReport(manifest);
  assert.ok(report.includes("| Corpus | Tool | Cold Build | Unchanged Refresh | 1-File Edit | Query Search | Store (MiB) | Peak RSS (MiB) |"));
  assert.ok(report.includes("| codebase-memory-mcp | 2/2 | 2/2 | Rust |"));
  assert.ok(report.includes("| GitNexus | 0/0 | 0/0 | — |"));
  assert.ok(report.includes("## Unverified Cells"));
  assert.ok(report.includes("| DevCouncil | gitnexus | cold | 0/2 | timeout |"));

  // Unverified cell for failed 0/0 peer stays unverified while verified peer updates with unchanged refresh wording
  const unverifiedGitNexus = {
    tool_id: "gitnexus",
    dimension_id: "index_build_incremental_time",
    status: "unverified",
    verification_path: "peer_stages",
    blocker_reason: "never measured",
  };
  const oldGortex = measuredCell("gortex", "index_build_incremental_time", EARLIER_REFRESH_REF, "old");
  const refreshed = refresh(matrixWith([unverifiedGitNexus, oldGortex]), { manifest });
  assert.deepEqual(cellOf(refreshed, "gitnexus", "index_build_incremental_time"), unverifiedGitNexus);
  assert.match(
    cellOf(refreshed, "gortex", "index_build_incremental_time").summary,
    /7\.40 s cold \(min of 2\), 0\.12 s unchanged refresh \(min of 2\), 0\.39 s 1-file edit \(min of 2\) on DevCouncil/
  );
});
