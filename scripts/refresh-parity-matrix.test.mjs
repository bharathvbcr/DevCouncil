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
  normalizeVersion,
  parseLinkedGrammarCount,
  refreshParityMatrixData,
  renderCompetitionReport,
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

test("parseLinkedGrammarCount reads grammar count from rust/fuzz/README.md", () => {
  const fuzzReadme = fs.readFileSync(path.join(REPO_ROOT, "rust", "fuzz", "README.md"), "utf8");
  assert.equal(parseLinkedGrammarCount(fuzzReadme), 33);
});

test("refreshParityMatrixData updates DevMap self-cells and all 5 local_graph peers with 0 stale cells", () => {
  const manifest = makeSampleManifest();
  const scipSummary = JSON.parse(
    fs.readFileSync(
      path.join(REPO_ROOT, "benchmarks", "results", "competition", "20261218-scip-accuracy", "summary.json"),
      "utf8"
    )
  );
  const accuracySummary = JSON.parse(
    fs.readFileSync(
      path.join(REPO_ROOT, "benchmarks", "results", "accuracy", "20261216-multirepo", "summary.json"),
      "utf8"
    )
  );

  const updated = refreshParityMatrixData(structuredClone(checkedInData), {
    competitionManifest: manifest,
    competitionRunDirRel: "benchmarks/results/competition/20261221-parity-refresh",
    scipSummary,
    scipRunDirRel: "benchmarks/results/competition/20261218-scip-accuracy",
    accuracySummary,
    accuracyRunDirRel: "benchmarks/results/accuracy/20261216-multirepo",
    schemas: { devmapStoreCurrent: 45, devmapStoreMinReader: 30 },
    mcpToolCount: 39,
    linkedGrammars: 33,
    updatedDate: "2026-12-21",
  });

  assert.equal(updated.updated_date, "2026-12-21");

  const stale = findStaleCells(updated, { maxAgeDays: 90, asOfDate: "2026-12-21" });
  assert.equal(stale.length, 0, `expected 0 stale cells, got ${stale.length}`);

  const devmapMcp = updated.cells.find(
    (c) => c.tool_id === "devmap" && c.dimension_id === "mcp_tool_coverage"
  );
  assert.ok(devmapMcp.summary.includes("39 native MCP tools"));

  const devmapLangs = updated.cells.find(
    (c) => c.tool_id === "devmap" && c.dimension_id === "languages_covered"
  );
  assert.ok(devmapLangs.summary.includes("33 linked"));

  const devmapIndex = updated.cells.find(
    (c) => c.tool_id === "devmap" && c.dimension_id === "index_build_incremental_time"
  );
  assert.ok(devmapIndex.summary.includes("schema 45"));
  assert.equal(
    devmapIndex.manifest_ref,
    "benchmarks/results/competition/20261221-parity-refresh/summary.json"
  );

  const devmapScip = updated.cells.find(
    (c) => c.tool_id === "devmap" && c.dimension_id === "symbol_reference_accuracy"
  );
  assert.equal(
    devmapScip.manifest_ref,
    "benchmarks/results/competition/20261218-scip-accuracy/summary.json"
  );
  assert.equal(devmapScip.verified_date, "2026-12-18");

  const devmapImpact = updated.cells.find(
    (c) => c.tool_id === "devmap" && c.dimension_id === "impact_affected_test_recall"
  );
  assert.equal(
    devmapImpact.manifest_ref,
    "benchmarks/results/accuracy/20261216-multirepo/summary.json"
  );
  assert.equal(devmapImpact.verified_date, "2026-12-17");

  // Every reproduced_run cell has manifest_ref and fresh verified_date
  for (const peer of ["codegraph", "codebase-memory-mcp", "graphify", "gitnexus", "gortex"]) {
    const idxCell = updated.cells.find(
      (c) => c.tool_id === peer && c.dimension_id === "index_build_incremental_time"
    );
    assert.equal(idxCell.status, "verified");
    assert.equal(idxCell.verified_date, "2026-12-21");
    assert.equal(
      idxCell.manifest_ref,
      "benchmarks/results/competition/20261221-parity-refresh/summary.json"
    );
  }

  // Structural validation passes without repoRoot (since sample run dir is synthetic)
  const errs = validateParityMatrix(updated, {
    repoRoot: null,
    failOnStale: true,
    maxAgeDays: 90,
    asOfDate: "2026-12-21",
  });
  assert.deepEqual(errs, []);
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
