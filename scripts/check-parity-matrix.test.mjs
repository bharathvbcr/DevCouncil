import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import {
  DATA_PATH,
  MARKDOWN_PATH,
  REPO_ROOT,
  REQUIRED_COMPETITORS,
  REQUIRED_DIMENSIONS,
  REQUIRED_INTERNAL_TOOLS,
  SCHEMA_VERSION,
  escapeCell,
  isValidIsoDate,
  isValidPinnedVersion,
  renderParityMatrixMarkdown,
  runParityMatrix,
  validateParityMatrix,
} from "./check-parity-matrix.mjs";

const checkedInData = JSON.parse(fs.readFileSync(DATA_PATH, "utf8"));

function cloneCheckedIn() {
  return structuredClone(checkedInData);
}

test("checked-in docs/parity/devmap.json passes schema v2 and 80-competitor-cell (88 total) validation", () => {
  assert.equal(checkedInData.schema_version, SCHEMA_VERSION);
  const errors = validateParityMatrix(checkedInData, { repoRoot: REPO_ROOT });
  assert.deepEqual(errors, []);

  assert.equal(REQUIRED_COMPETITORS.length, 10);
  const expectedPeers = [
    "sourcegraph-scip",
    "github-codeql",
    "semgrep",
    "aider-repo-map",
    "serena",
    "codegraph",
    "codebase-memory-mcp",
    "graphify",
    "gitnexus",
    "gortex",
  ];
  for (const id of expectedPeers) {
    assert.ok(REQUIRED_COMPETITORS.includes(id), `expected REQUIRED_COMPETITORS to include "${id}"`);
  }

  const toolIds = new Set(checkedInData.tools.map((t) => t.id));
  for (const id of [...REQUIRED_INTERNAL_TOOLS, ...REQUIRED_COMPETITORS]) {
    assert.ok(toolIds.has(id), `expected tool "${id}" to be present`);
  }
  assert.equal(toolIds.size, 11);

  const dimIds = new Set(checkedInData.dimensions.map((d) => d.id));
  for (const id of REQUIRED_DIMENSIONS) {
    assert.ok(dimIds.has(id), `expected dimension "${id}" to be present`);
  }
  assert.equal(dimIds.size, REQUIRED_DIMENSIONS.length);

  const selfCells = checkedInData.cells.filter(
    (c) => REQUIRED_INTERNAL_TOOLS.includes(c.tool_id) && REQUIRED_DIMENSIONS.includes(c.dimension_id)
  );
  assert.equal(selfCells.length, 8);

  const competitorCells = checkedInData.cells.filter(
    (c) => REQUIRED_COMPETITORS.includes(c.tool_id) && REQUIRED_DIMENSIONS.includes(c.dimension_id)
  );
  assert.equal(competitorCells.length, 80);
  assert.equal(checkedInData.cells.length, 88);
});

test("checked-in docs/parity/devmap.md matches rendered output with zero drift", () => {
  const result = runParityMatrix({ check: true });
  assert.equal(result.ok, true, result.errors.join("\n"));
  assert.equal(result.drifted, false);
  assert.equal(fs.readFileSync(MARKDOWN_PATH, "utf8"), renderParityMatrixMarkdown(checkedInData));
});

test("isValidIsoDate accepts valid calendar dates and rejects malformed or impossible dates", () => {
  assert.equal(isValidIsoDate("2026-09-14"), true);
  assert.equal(isValidIsoDate("2024-02-29"), true);
  assert.equal(isValidIsoDate("2026-02-29"), false);
  assert.equal(isValidIsoDate("2026-13-01"), false);
  assert.equal(isValidIsoDate("09/14/2026"), false);
  assert.equal(isValidIsoDate(""), false);
  assert.equal(isValidIsoDate(null), false);
});

test("validation rejects verified cell missing verified_date and names competitor and dimension", () => {
  const data = cloneCheckedIn();
  const cell = data.cells.find(
    (c) => c.tool_id === "sourcegraph-scip" && c.dimension_id === "query_latency"
  );
  Object.assign(cell, {
    status: "verified",
    summary: "Measured latency",
    pinned_version: "0.4.0",
    source_type: "public_doc",
    source_ref: "https://example.com/scip",
  });

  const errors = validateParityMatrix(data, { repoRoot: REPO_ROOT });
  assert.ok(
    errors.some(
      (e) =>
        e.includes("Sourcegraph/SCIP") &&
        e.includes("Query latency") &&
        e.includes("verified_date")
    ),
    `unexpected errors: ${errors.join("; ")}`
  );
});

test("validation rejects verified cell missing pinned_version and names competitor and dimension", () => {
  const data = cloneCheckedIn();
  const cell = data.cells.find(
    (c) => c.tool_id === "semgrep" && c.dimension_id === "store_size"
  );
  Object.assign(cell, {
    status: "verified",
    summary: "Measured store",
    verified_date: "2026-12-17",
    source_type: "public_doc",
    source_ref: "https://semgrep.dev/docs/",
  });

  const errors = validateParityMatrix(data, { repoRoot: REPO_ROOT });
  assert.ok(
    errors.some(
      (e) =>
        e.includes("Semgrep") &&
        e.includes("Store size") &&
        e.includes("pinned_version")
    ),
    `unexpected errors: ${errors.join("; ")}`
  );
});

test("validation rejects invalid source_type, non-https URL, and missing repo-relative source_ref", () => {
  const data = cloneCheckedIn();
  const c1 = data.cells.find(
    (c) => c.tool_id === "github-codeql" && c.dimension_id === "query_latency"
  );
  Object.assign(c1, {
    status: "verified",
    summary: "Measured latency",
    pinned_version: "2.20.0",
    verified_date: "2026-12-17",
    source_type: "blog_post",
    source_ref: "http://example.com/insecure",
  });

  const c2 = data.cells.find(
    (c) => c.tool_id === "serena" && c.dimension_id === "index_build_incremental_time"
  );
  Object.assign(c2, {
    status: "verified",
    summary: "Measured index time",
    pinned_version: "0.1.0",
    verified_date: "2026-12-17",
    source_type: "reproduced_run",
    source_ref: "benchmarks/results/does-not-exist/REPORT.md",
  });

  const errors = validateParityMatrix(data, { repoRoot: REPO_ROOT });
  assert.ok(errors.some((e) => e.includes("GitHub CodeQL") && e.includes("source_type")));
  assert.ok(errors.some((e) => e.includes("GitHub CodeQL") && e.includes("https://")));
  assert.ok(errors.some((e) => e.includes("Serena") && e.includes("does not exist")));
});

test("validation rejects out-of-scope tools, missing competitor cell, duplicate cell, and invalid status", () => {
  const outOfScopeData = cloneCheckedIn();
  outOfScopeData.tools.push({
    id: "greptile",
    name: "Greptile",
    category: "competitor",
  });
  const outOfScopeErrs = validateParityMatrix(outOfScopeData, { repoRoot: REPO_ROOT });
  assert.ok(
    outOfScopeErrs.some((e) => e.includes("greptile") && e.includes("out-of-scope")),
    `unexpected errors: ${outOfScopeErrs.join("; ")}`
  );

  const missingData = cloneCheckedIn();
  missingData.cells = missingData.cells.filter(
    (c) => !(c.tool_id === "aider-repo-map" && c.dimension_id === "store_size")
  );
  const missingErrs = validateParityMatrix(missingData, { repoRoot: REPO_ROOT });
  assert.ok(
    missingErrs.some((e) => e.includes("Aider repo-map") && e.includes("Store size")),
    `unexpected errors: ${missingErrs.join("; ")}`
  );

  const dupData = cloneCheckedIn();
  dupData.cells.push({
    tool_id: "serena",
    dimension_id: "query_latency",
    status: "unverified",
  });
  const dupErrs = validateParityMatrix(dupData, { repoRoot: REPO_ROOT });
  assert.ok(dupErrs.some((e) => e.includes("Serena") && e.includes("duplicate cell")));

  const badStatusData = cloneCheckedIn();
  badStatusData.cells[0].status = "partial";
  const badStatusErrs = validateParityMatrix(badStatusData, { repoRoot: REPO_ROOT });
  assert.ok(badStatusErrs.some((e) => e.includes('"status" must be "verified" or "unverified"')));
});

test("renderer displays unverified for unverified cells and detects Markdown drift in --check mode", () => {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "parity-matrix-test-"));
  try {
    const tmpJson = path.join(tmpDir, "devmap.json");
    const tmpMd = path.join(tmpDir, "devmap.md");
    fs.writeFileSync(tmpJson, JSON.stringify(checkedInData, null, 2), "utf8");

    const genRes = runParityMatrix({
      dataPath: tmpJson,
      markdownPath: tmpMd,
      repoRoot: REPO_ROOT,
      check: false,
    });
    assert.equal(genRes.ok, true);
    const md = fs.readFileSync(tmpMd, "utf8");
    assert.ok(md.includes("`unverified`"));
    assert.ok(md.includes("Sourcegraph/SCIP"));
    assert.ok(md.includes("DevMap"));
    assert.ok(md.includes("../../benchmarks/results/competition/20261105-orbit/REPORT.md"));

    const cleanCheck = runParityMatrix({
      dataPath: tmpJson,
      markdownPath: tmpMd,
      repoRoot: REPO_ROOT,
      check: true,
    });
    assert.equal(cleanCheck.ok, true);
    assert.equal(cleanCheck.drifted, false);

    // Introduce drift
    fs.writeFileSync(tmpMd, md + "\n<!-- manual edit -->\n", "utf8");
    const driftCheck = runParityMatrix({
      dataPath: tmpJson,
      markdownPath: tmpMd,
      repoRoot: REPO_ROOT,
      check: true,
    });
    assert.equal(driftCheck.ok, false);
    assert.equal(driftCheck.drifted, true);
    assert.ok(driftCheck.errors.some((e) => e.includes("drifted")));
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});

test("CLI --check exits 0 on checked-in files", () => {
  const out = execFileSync(process.execPath, [path.join(REPO_ROOT, "scripts", "check-parity-matrix.mjs"), "--check"], {
    encoding: "utf8",
  });
  assert.ok(out.includes("up to date"));
});

test("escapeCell escapes a backslash before the pipe it would otherwise cancel", () => {
  assert.equal(escapeCell("a\\|b"), "a\\\\\\|b");
  assert.equal(escapeCell(" x\ny "), "x y");
});

test("isValidPinnedVersion accepts semver, release tags, and 7-40 char hex hashes and rejects generic doc labels", () => {
  assert.equal(isValidPinnedVersion("0.2.2"), true);
  assert.equal(isValidPinnedVersion("v1.190.0"), true);
  assert.equal(isValidPinnedVersion("0.2.5 (schema 29)"), true);
  assert.equal(isValidPinnedVersion("20261214-multirepo"), true);
  assert.equal(isValidPinnedVersion("codeql-cli/v2.27.7"), true);
  assert.equal(isValidPinnedVersion("d3679f8"), true);
  assert.equal(isValidPinnedVersion("d3679f8813972e5127453abb5036815e71b9fc17"), true);

  assert.equal(isValidPinnedVersion("semgrep docs"), false);
  assert.equal(isValidPinnedVersion("sourcegraph/scip docs"), false);
  assert.equal(isValidPinnedVersion("github/codeql-cli docs"), false);
  assert.equal(isValidPinnedVersion("aider docs"), false);
  assert.equal(isValidPinnedVersion("oraios/serena docs"), false);
  assert.equal(isValidPinnedVersion("v1.0.0 docs"), false);
  assert.equal(isValidPinnedVersion("latest"), false);
  assert.equal(isValidPinnedVersion("main"), false);
  assert.equal(isValidPinnedVersion("abc123"), false);
  assert.equal(isValidPinnedVersion(""), false);
  assert.equal(isValidPinnedVersion(null), false);
});

test("validation rejects generic docs label in pinned_version and names tool, dimension, and version format", () => {
  const data = cloneCheckedIn();
  const cell = data.cells.find(
    (c) => c.tool_id === "semgrep" && c.dimension_id === "languages_covered"
  );
  Object.assign(cell, {
    status: "verified",
    summary: "30+ languages",
    pinned_version: "semgrep docs",
    verified_date: "2026-12-18",
    source_type: "public_doc",
    source_ref: "https://semgrep.dev/docs/supported-languages",
  });

  const errors = validateParityMatrix(data, { repoRoot: REPO_ROOT });
  assert.ok(
    errors.some(
      (e) =>
        e.includes("Semgrep") &&
        e.includes("Languages covered") &&
        e.includes("pinned_version") &&
        e.includes("semgrep docs")
    ),
    `unexpected errors: ${errors.join("; ")}`
  );
});

test("validation accepts semver and commit-hash pins and frozen 20260914-v0.2.2 benchmark citations for local graph peers", () => {
  const data = cloneCheckedIn();
  const expectedLocalPeers = new Map([
    ["codegraph", "1.6.0"],
    ["codebase-memory-mcp", "0.10.8"],
    ["graphify", "0.9.59"],
    ["gitnexus", "1.6.9"],
    ["gortex", "0.64.3"],
  ]);

  for (const [peerId, expectedVersion] of expectedLocalPeers.entries()) {
    const verifiedCells = data.cells.filter(
      (c) => c.tool_id === peerId && c.status === "verified"
    );
    assert.ok(
      verifiedCells.length >= 3,
      `expected at least 3 verified quantitative cells for ${peerId}, found ${verifiedCells.length}`
    );
    for (const cell of verifiedCells) {
      assert.equal(cell.pinned_version, expectedVersion);
      assert.equal(cell.source_type, "reproduced_run");
      assert.equal(cell.source_ref, "benchmarks/results/competition/20260914-v0.2.2/REPORT.md");
    }
  }

  // Also confirm a 7-char hex commit hash pin is accepted by the validator
  const commitCell = data.cells.find(
    (c) => c.tool_id === "serena" && c.dimension_id === "languages_covered"
  );
  commitCell.pinned_version = "d3679f8";
  const errors = validateParityMatrix(data, { repoRoot: REPO_ROOT });
  assert.deepEqual(errors, []);
});

test("rendered Markdown header reflects 10 peers and keeps table column counts consistent", () => {
  const md = renderParityMatrixMarkdown(checkedInData);
  assert.ok(md.includes("10"), "expected rendered header to mention 10 peers");
  assert.ok(!md.includes("against 5 leading"), "expected stale 5-competitor wording to be removed");
  assert.ok(md.includes("/88 total cells verified"), "expected 88 total cells in coverage line");
  assert.ok(md.includes("/80 competitor cells verified"), "expected 80 competitor cells in coverage line");

  const matrixSection = md.split("## Parity Matrix")[1].split("## Verified Citations")[0];
  const tableLines = matrixSection
    .split("\n")
    .map((line) => line.trim())
    .filter((line) => line.startsWith("|"));
  assert.equal(tableLines.length, 2 + REQUIRED_DIMENSIONS.length);

  const countColumns = (row) => row.replace(/\\\|/g, "").split("|").length - 2;
  const expectedCols = 1 + 1 + REQUIRED_COMPETITORS.length; // Dimension + DevMap + 10 peers = 12
  for (const row of tableLines) {
    assert.equal(countColumns(row), expectedCols, `broken Markdown table row: ${row}`);
  }
});
