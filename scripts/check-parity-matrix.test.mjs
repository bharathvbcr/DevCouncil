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
  escapeCell,
  isValidIsoDate,
  renderParityMatrixMarkdown,
  runParityMatrix,
  validateParityMatrix,
} from "./check-parity-matrix.mjs";

const checkedInData = JSON.parse(fs.readFileSync(DATA_PATH, "utf8"));

function cloneCheckedIn() {
  return structuredClone(checkedInData);
}

test("checked-in docs/parity-matrix.json passes schema and 110-competitor-cell validation", () => {
  const errors = validateParityMatrix(checkedInData, { repoRoot: REPO_ROOT });
  assert.deepEqual(errors, []);

  const toolIds = new Set(checkedInData.tools.map((t) => t.id));
  for (const id of [...REQUIRED_INTERNAL_TOOLS, ...REQUIRED_COMPETITORS]) {
    assert.ok(toolIds.has(id), `expected tool "${id}" to be present`);
  }

  const dimIds = new Set(checkedInData.dimensions.map((d) => d.id));
  for (const id of REQUIRED_DIMENSIONS) {
    assert.ok(dimIds.has(id), `expected dimension "${id}" to be present`);
  }

  const competitorCells = checkedInData.cells.filter(
    (c) => REQUIRED_COMPETITORS.includes(c.tool_id) && REQUIRED_DIMENSIONS.includes(c.dimension_id)
  );
  assert.equal(competitorCells.length, 110);
});

test("checked-in docs/parity-matrix.md matches rendered output with zero drift", () => {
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
    (c) => c.tool_id === "semgrep" && c.dimension_id === "languages_covered"
  );
  Object.assign(cell, {
    status: "verified",
    summary: "30+ languages",
    verified_date: "2026-12-15",
    source_type: "public_doc",
    source_ref: "https://semgrep.dev/docs/supported-languages/",
  });

  const errors = validateParityMatrix(data, { repoRoot: REPO_ROOT });
  assert.ok(
    errors.some(
      (e) =>
        e.includes("Semgrep") &&
        e.includes("Languages covered") &&
        e.includes("pinned_version")
    ),
    `unexpected errors: ${errors.join("; ")}`
  );
});

test("validation rejects invalid source_type, non-https URL, and missing repo-relative source_ref", () => {
  const data = cloneCheckedIn();
  const c1 = data.cells.find(
    (c) => c.tool_id === "claude-code" && c.dimension_id === "mcp_tool_coverage"
  );
  Object.assign(c1, {
    status: "verified",
    summary: "Supports MCP",
    pinned_version: "1.0.0",
    verified_date: "2026-12-15",
    source_type: "blog_post",
    source_ref: "http://example.com/insecure",
  });

  const c2 = data.cells.find(
    (c) => c.tool_id === "codex-cli" && c.dimension_id === "install_footprint"
  );
  Object.assign(c2, {
    status: "verified",
    summary: "Measured install",
    pinned_version: "0.1.0",
    verified_date: "2026-12-15",
    source_type: "reproduced_run",
    source_ref: "benchmarks/results/does-not-exist/REPORT.md",
  });

  const errors = validateParityMatrix(data, { repoRoot: REPO_ROOT });
  assert.ok(errors.some((e) => e.includes("Claude Code") && e.includes("source_type")));
  assert.ok(errors.some((e) => e.includes("Claude Code") && e.includes("https://")));
  assert.ok(errors.some((e) => e.includes("Codex CLI") && e.includes("does not exist")));
});

test("validation rejects missing competitor cell, duplicate cell, and invalid status", () => {
  const missingData = cloneCheckedIn();
  missingData.cells = missingData.cells.filter(
    (c) => !(c.tool_id === "devcontainers" && c.dimension_id === "secret_containment")
  );
  const missingErrs = validateParityMatrix(missingData, { repoRoot: REPO_ROOT });
  assert.ok(
    missingErrs.some((e) => e.includes("Devcontainers") && e.includes("Secret containment")),
    `unexpected errors: ${missingErrs.join("; ")}`
  );

  const dupData = cloneCheckedIn();
  dupData.cells.push({
    tool_id: "greptile",
    dimension_id: "review_finding_precision",
    status: "unverified",
  });
  const dupErrs = validateParityMatrix(dupData, { repoRoot: REPO_ROOT });
  assert.ok(dupErrs.some((e) => e.includes("Greptile") && e.includes("duplicate cell")));

  const badStatusData = cloneCheckedIn();
  badStatusData.cells[0].status = "partial";
  const badStatusErrs = validateParityMatrix(badStatusData, { repoRoot: REPO_ROOT });
  assert.ok(badStatusErrs.some((e) => e.includes('"status" must be "verified" or "unverified"')));
});

test("renderer displays unverified for unverified cells and detects Markdown drift in --check mode", () => {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "parity-matrix-test-"));
  try {
    const tmpJson = path.join(tmpDir, "parity-matrix.json");
    const tmpMd = path.join(tmpDir, "parity-matrix.md");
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
    assert.ok(md.includes("DevCouncil (DevMap)"));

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
