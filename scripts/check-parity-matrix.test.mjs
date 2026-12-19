import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import * as parity from "./check-parity-matrix.mjs";

const {
  DATA_PATH,
  MARKDOWN_PATH,
  REPO_ROOT,
  REQUIRED_COMPETITORS,
  REQUIRED_DIMENSIONS,
  REQUIRED_INTERNAL_TOOLS,
  SCHEMA_VERSION,
  escapeCell,
  isValidIsoDate,
  renderParityMatrixMarkdown,
  runParityMatrix,
  validateParityMatrix,
} = parity;

const checkedInData = JSON.parse(fs.readFileSync(DATA_PATH, "utf8"));

function cloneCheckedIn() {
  return structuredClone(checkedInData);
}

test("checked-in docs/parity/devmap.json passes schema v3 and 80-competitor-cell validation", () => {
  assert.equal(SCHEMA_VERSION, 3);
  assert.equal(checkedInData.schema_version, 3);
  assert.equal(REQUIRED_COMPETITORS.length, 10);
  const errors = validateParityMatrix(checkedInData, { repoRoot: REPO_ROOT });
  assert.deepEqual(errors, []);

  const toolIds = new Set(checkedInData.tools.map((t) => t.id));
  for (const id of [...REQUIRED_INTERNAL_TOOLS, ...REQUIRED_COMPETITORS]) {
    assert.ok(toolIds.has(id), `expected tool "${id}" to be present`);
  }
  assert.equal(toolIds.size, 11);

  const codeIntelTools = checkedInData.tools.filter((t) => t.peer_group === "code_intelligence");
  const localGraphTools = checkedInData.tools.filter((t) => t.peer_group === "local_graph");
  assert.equal(codeIntelTools.length, 5);
  assert.equal(localGraphTools.length, 5);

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

test("checked-in docs/parity/devmap.md and docs/devmap/comparison.md match rendered output with zero drift", () => {
  const result = runParityMatrix({ check: true });
  assert.equal(result.ok, true, result.errors.join("\n"));
  assert.equal(result.drifted, false);
  assert.equal(fs.readFileSync(MARKDOWN_PATH, "utf8"), renderParityMatrixMarkdown(checkedInData));
  assert.ok(typeof parity.COMPARISON_PATH === "string", "expected COMPARISON_PATH export");
  const comparisonMd = fs.readFileSync(parity.COMPARISON_PATH, "utf8");
  assert.ok(comparisonMd.includes("<!-- BEGIN GENERATED: devmap-parity-overview -->"));
  assert.ok(comparisonMd.includes("<!-- END GENERATED: devmap-parity-overview -->"));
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

test("isValidPinnedVersion accepts semver, release tags, and commit hashes while rejecting generic doc labels", () => {
  assert.equal(typeof parity.isValidPinnedVersion, "function", "expected isValidPinnedVersion export");
  for (const valid of [
    "0.2.2",
    "v0.10.0",
    "v2.27.7",
    "1.6.0",
    "0.163.0-38-g3d379c2",
    "1.0.0+build.42",
    "release-2026.09.14",
    "1d68048",
    "1d680486869d922933146725cfe8b07f5c20ae92",
  ]) {
    assert.equal(parity.isValidPinnedVersion(valid), true, `expected ${JSON.stringify(valid)} to be valid`);
  }

  for (const invalid of [
    "",
    "   ",
    "semgrep docs",
    "aider docs",
    "sourcegraph/scip docs",
    "github/codeql-cli docs",
    "oraios/serena docs",
    "latest",
    "main",
    "abc123",
    "not-a-version",
    "0.2.5 (schema 29)",
  ]) {
    assert.equal(parity.isValidPinnedVersion(invalid), false, `expected ${JSON.stringify(invalid)} to be rejected`);
  }
});

test("validation rejects generic documentation labels in pinned_version and missing/wrong peer_group", () => {
  const data = cloneCheckedIn();
  const cell = data.cells.find(
    (c) => c.tool_id === "semgrep" && c.dimension_id === "languages_covered"
  );
  cell.pinned_version = "semgrep docs";

  const aiderCell = data.cells.find(
    (c) => c.tool_id === "aider-repo-map" && c.dimension_id === "languages_covered"
  );
  aiderCell.pinned_version = "aider docs";

  const semgrepTool = data.tools.find((t) => t.id === "semgrep");
  semgrepTool.peer_group = "local_graph";

  const errors = validateParityMatrix(data, { repoRoot: REPO_ROOT });
  assert.ok(
    errors.some((e) => e.includes("Semgrep") && e.includes("pinned_version")),
    `unexpected errors: ${errors.join("; ")}`
  );
  assert.ok(
    errors.some((e) => e.includes("Aider repo-map") && e.includes("pinned_version")),
    `unexpected errors: ${errors.join("; ")}`
  );
  assert.ok(
    errors.some((e) => e.includes("semgrep") && e.includes("peer_group")),
    `unexpected errors: ${errors.join("; ")}`
  );
});

test("validation cross-checks manifest_ref version and run_date against summary.json read-only", () => {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "parity-manifest-test-"));
  try {
    const runDir = path.join(tmpDir, "benchmarks", "results", "competition", "20261201-sample");
    fs.mkdirSync(runDir, { recursive: true });
    fs.writeFileSync(
      path.join(runDir, "REPORT.md"),
      "# Sample Report\n",
      "utf8"
    );
    fs.writeFileSync(
      path.join(runDir, "summary.json"),
      JSON.stringify(
        {
          schema_version: 1,
          run_id: "20261201-sample",
          run_date: "2026-12-01",
          session_id: "20261201-sample",
          title: "Sample",
          report_path: "REPORT.md",
          raw_paths: ["summary.json"],
          repeat_count: 3,
          interleaved: true,
          primary_statistic: "min",
          tools: {
            codegraph: { label: "CodeGraph", version: "1.6.0" },
          },
          corpora: [{ name: "DevCouncil" }],
          metrics: [{ corpus: "DevCouncil", stage: "cold", tool: "codegraph", unit: "s", n: 3, min: 1, median: 1, max: 1 }],
        },
        null,
        2
      ),
      "utf8"
    );

    const data = cloneCheckedIn();
    // Keep only cells pointing to https or our temp manifest so repoRoot=tmpDir works
    for (const c of data.cells) {
      if (c.status === "verified" && typeof c.source_ref === "string" && !c.source_ref.startsWith("https://")) {
        c.source_ref = "benchmarks/results/competition/20261201-sample/REPORT.md";
        delete c.manifest_ref;
      }
    }

    const cgCell = data.cells.find(
      (c) => c.tool_id === "codegraph" && c.dimension_id === "index_build_incremental_time"
    );
    assert.ok(cgCell, "expected codegraph cell in schema v3");

    // 1. Matching date and version passes
    Object.assign(cgCell, {
      status: "verified",
      summary: "Sample timing",
      pinned_version: "1.6.0",
      verified_date: "2026-12-01",
      source_type: "reproduced_run",
      source_ref: "benchmarks/results/competition/20261201-sample/REPORT.md",
      manifest_ref: "benchmarks/results/competition/20261201-sample/summary.json",
    });
    assert.deepEqual(validateParityMatrix(data, { repoRoot: tmpDir }), []);

    // 2. Version mismatch fails
    cgCell.pinned_version = "1.6.1";
    const versionErrs = validateParityMatrix(data, { repoRoot: tmpDir });
    assert.ok(
      versionErrs.some((e) => e.includes("CodeGraph") && e.includes("1.6.1") && e.includes("1.6.0")),
      `expected version mismatch error, got: ${versionErrs.join("; ")}`
    );

    // 3. Date mismatch fails
    cgCell.pinned_version = "1.6.0";
    cgCell.verified_date = "2026-12-02";
    const dateErrs = validateParityMatrix(data, { repoRoot: tmpDir });
    assert.ok(
      dateErrs.some((e) => e.includes("CodeGraph") && e.includes("2026-12-02") && e.includes("2026-12-01")),
      `expected date mismatch error, got: ${dateErrs.join("; ")}`
    );

    // 4. manifest_ref on public_doc fails
    cgCell.verified_date = "2026-12-01";
    cgCell.source_type = "public_doc";
    const typeErrs = validateParityMatrix(data, { repoRoot: tmpDir });
    assert.ok(
      typeErrs.some((e) => e.includes("manifest_ref") && e.includes("reproduced_run")),
      `expected manifest_ref source_type error, got: ${typeErrs.join("; ")}`
    );
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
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
    peer_group: "code_intelligence",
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

test("renderer outputs grouped peer tables and detects drift in both devmap.md and comparison.md", () => {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "parity-matrix-test-"));
  try {
    const tmpJson = path.join(tmpDir, "devmap.json");
    const tmpMd = path.join(tmpDir, "devmap.md");
    const tmpComp = path.join(tmpDir, "comparison.md");
    fs.writeFileSync(tmpJson, JSON.stringify(checkedInData, null, 2), "utf8");
    fs.writeFileSync(
      tmpComp,
      [
        "# Comparison",
        "",
        "<!-- BEGIN GENERATED: devmap-comparison-summary -->",
        "untouched benchmark summary",
        "<!-- END GENERATED: devmap-comparison-summary -->",
        "",
        "## 10-Peer Parity Coverage",
        "",
        "<!-- BEGIN GENERATED: devmap-parity-overview -->",
        "stale overview",
        "<!-- END GENERATED: devmap-parity-overview -->",
        "",
      ].join("\n"),
      "utf8"
    );

    const genRes = runParityMatrix({
      dataPath: tmpJson,
      markdownPath: tmpMd,
      comparisonPath: tmpComp,
      repoRoot: REPO_ROOT,
      check: false,
    });
    assert.equal(genRes.ok, true, genRes.errors.join("\n"));

    const md = fs.readFileSync(tmpMd, "utf8");
    assert.ok(md.includes("`unverified`"));
    assert.ok(md.includes("### Code Intelligence Peers"));
    assert.ok(md.includes("### Local Code-Graph Peers"));
    assert.ok(md.includes("| Dimension | DevMap | Sourcegraph/SCIP | GitHub CodeQL | Semgrep | Aider repo-map | Serena |"));
    assert.ok(md.includes("| Dimension | DevMap | CodeGraph | codebase-memory-mcp | Graphify | GitNexus | Gortex |"));
    assert.ok(md.includes("## Verified Citations"));
    assert.ok(md.includes("../../benchmarks/results/competition/20261105-orbit/REPORT.md"));

    const comp = fs.readFileSync(tmpComp, "utf8");
    assert.ok(comp.includes("untouched benchmark summary"), "unrelated gen-benchmark-docs block must be preserved");
    assert.ok(!comp.includes("stale overview"), "devmap-parity-overview block must be updated");
    assert.ok(comp.includes("Sourcegraph/SCIP"));
    assert.ok(comp.includes("CodeGraph"));
    assert.ok(comp.includes("../parity/devmap.md#verified-citations"));

    const cleanCheck = runParityMatrix({
      dataPath: tmpJson,
      markdownPath: tmpMd,
      comparisonPath: tmpComp,
      repoRoot: REPO_ROOT,
      check: true,
    });
    assert.equal(cleanCheck.ok, true, cleanCheck.errors.join("\n"));
    assert.equal(cleanCheck.drifted, false);

    // Introduce drift in devmap.md
    fs.writeFileSync(tmpMd, md + "\n<!-- manual edit -->\n", "utf8");
    const mdDriftCheck = runParityMatrix({
      dataPath: tmpJson,
      markdownPath: tmpMd,
      comparisonPath: tmpComp,
      repoRoot: REPO_ROOT,
      check: true,
    });
    assert.equal(mdDriftCheck.ok, false);
    assert.equal(mdDriftCheck.drifted, true);
    assert.ok(mdDriftCheck.errors.some((e) => e.includes("drifted")));

    // Restore devmap.md and introduce drift in comparison.md
    fs.writeFileSync(tmpMd, md, "utf8");
    fs.writeFileSync(tmpComp, comp.replace("CodeGraph", "StaleGraph"), "utf8");
    const compDriftCheck = runParityMatrix({
      dataPath: tmpJson,
      markdownPath: tmpMd,
      comparisonPath: tmpComp,
      repoRoot: REPO_ROOT,
      check: true,
    });
    assert.equal(compDriftCheck.ok, false);
    assert.equal(compDriftCheck.drifted, true);
    assert.ok(compDriftCheck.errors.some((e) => e.includes("comparison.md") || e.includes("devmap-parity-overview")));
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
