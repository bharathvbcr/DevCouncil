import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import * as parity from "./check-parity-matrix.mjs";

const {
  DATA_PATH,
  DEFAULT_STALENESS_DAYS,
  MARKDOWN_PATH,
  REPO_ROOT,
  REQUIRED_COMPETITORS,
  REQUIRED_DIMENSIONS,
  REQUIRED_INTERNAL_TOOLS,
  SCHEMA_VERSION,
  VERIFICATION_PATHS,
  ageInDays,
  computeUnverifiedSummary,
  escapeCell,
  findStaleCells,
  isValidIsoDate,
  renderParityMatrixMarkdown,
  runParityMatrix,
  validateParityMatrix,
} = parity;

const checkedInData = JSON.parse(fs.readFileSync(DATA_PATH, "utf8"));

function cloneCheckedIn() {
  return structuredClone(checkedInData);
}

test("checked-in docs/parity/devmap.json passes schema v4 and 90-competitor-cell validation", () => {
  assert.equal(SCHEMA_VERSION, 4);
  assert.equal(checkedInData.schema_version, 4);
  assert.equal(REQUIRED_COMPETITORS.length, 10);
  assert.ok(REQUIRED_DIMENSIONS.includes("embeddability"), 'expected "embeddability" in REQUIRED_DIMENSIONS');
  assert.equal(REQUIRED_DIMENSIONS.length, 9);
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
  assert.equal(selfCells.length, 9);

  const competitorCells = checkedInData.cells.filter(
    (c) => REQUIRED_COMPETITORS.includes(c.tool_id) && REQUIRED_DIMENSIONS.includes(c.dimension_id)
  );
  assert.equal(competitorCells.length, 90);
  assert.equal(checkedInData.cells.length, 99);

  // All 11 embeddability cells and 7 doc-backed local_graph cells must be verified
  const embedCells = checkedInData.cells.filter((c) => c.dimension_id === "embeddability");
  assert.equal(embedCells.length, 11);
  assert.ok(embedCells.every((c) => c.status === "verified"), "all 11 embeddability cells must be verified");

  const docLocalGraphPairs = [
    ["codegraph", "mcp_tool_coverage"],
    ["codebase-memory-mcp", "mcp_tool_coverage"],
    ["codebase-memory-mcp", "install_footprint"],
    ["graphify", "mcp_tool_coverage"],
    ["gitnexus", "mcp_tool_coverage"],
    ["gortex", "mcp_tool_coverage"],
    ["gortex", "install_footprint"],
  ];
  for (const [toolId, dimId] of docLocalGraphPairs) {
    const cell = checkedInData.cells.find((c) => c.tool_id === toolId && c.dimension_id === dimId);
    assert.ok(cell, `expected cell ${toolId} x ${dimId}`);
    assert.equal(cell.status, "verified", `expected ${toolId} x ${dimId} to be verified`);
  }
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
        c.source_type = "public_doc";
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
    assert.ok(md.includes("**Embeddability**"));
    assert.ok(md.includes("### Code Intelligence Peers"));
    assert.ok(md.includes("### Local Code-Graph Peers"));
    assert.ok(md.includes("| Dimension | DevMap | Sourcegraph/SCIP | GitHub CodeQL | Semgrep | Aider repo-map | Serena |"));
    assert.ok(md.includes("| Dimension | DevMap | CodeGraph | codebase-memory-mcp | Graphify | GitNexus | Gortex |"));
    assert.ok(md.includes("0 stale cells"));
    assert.ok(md.includes("## Unverified Cells"));
    assert.ok(md.includes("`accuracy_harness`"));
    assert.ok(md.includes("`competition_bench`"));
    assert.ok(md.includes("## Verified Citations"));
    assert.ok(md.includes("../../benchmarks/results/accuracy/20261225-peer-impact/REPORT.md"));
    assert.ok(!md.includes("20261221-sixtool"));

    const comp = fs.readFileSync(tmpComp, "utf8");
    assert.ok(comp.includes("untouched benchmark summary"), "unrelated gen-benchmark-docs block must be preserved");
    assert.ok(!comp.includes("stale overview"), "devmap-parity-overview block must be updated");
    assert.ok(comp.includes("Sourcegraph/SCIP"));
    assert.ok(comp.includes("CodeGraph"));
    assert.ok(comp.includes("Stale (>90d):"));
    assert.ok(comp.includes("Unverified paths:"));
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

test("validation rejects unverified cells missing or with invalid verification_path or blocker_reason", () => {
  const data = cloneCheckedIn();
  const c1 = data.cells.find(
    (c) => c.tool_id === "sourcegraph-scip" && c.dimension_id === "impact_affected_test_recall"
  );
  assert.equal(c1.status, "unverified");
  delete c1.verification_path;

  const c2 = data.cells.find(
    (c) => c.tool_id === "github-codeql" && c.dimension_id === "impact_affected_test_recall"
  );
  c2.verification_path = "manual_guess";

  const c3 = data.cells.find(
    (c) => c.tool_id === "serena" && c.dimension_id === "impact_affected_test_recall"
  );
  c3.blocker_reason = "   ";

  const errors = validateParityMatrix(data, { repoRoot: REPO_ROOT });
  assert.ok(
    errors.some((e) => e.includes("Sourcegraph/SCIP") && e.includes("verification_path")),
    `expected missing verification_path error, got: ${errors.join("; ")}`
  );
  assert.ok(
    errors.some((e) => e.includes("GitHub CodeQL") && e.includes("verification_path") && e.includes("manual_guess")),
    `expected invalid verification_path error, got: ${errors.join("; ")}`
  );
  assert.ok(
    errors.some((e) => e.includes("Serena") && e.includes("blocker_reason")),
    `expected empty blocker_reason error, got: ${errors.join("; ")}`
  );
  assert.deepEqual(VERIFICATION_PATHS, ["public_doc", "accuracy_harness", "competition_bench", "not_applicable"]);
});

test("validation rejects missing embeddability dimension or missing embeddability cell", () => {
  const missingDim = cloneCheckedIn();
  missingDim.dimensions = missingDim.dimensions.filter((d) => d.id !== "embeddability");
  missingDim.cells = missingDim.cells.filter((c) => c.dimension_id !== "embeddability");
  const dimErrs = validateParityMatrix(missingDim, { repoRoot: REPO_ROOT });
  assert.ok(
    dimErrs.some((e) => e.includes('missing required dimension "embeddability"')),
    `expected missing embeddability dimension error, got: ${dimErrs.join("; ")}`
  );

  const missingCell = cloneCheckedIn();
  missingCell.cells = missingCell.cells.filter(
    (c) => !(c.tool_id === "devmap" && c.dimension_id === "embeddability")
  );
  const cellErrs = validateParityMatrix(missingCell, { repoRoot: REPO_ROOT });
  assert.ok(
    cellErrs.some((e) => e.includes("DevMap") && e.includes("Embeddability")),
    `expected missing DevMap embeddability cell error, got: ${cellErrs.join("; ")}`
  );
});

test("staleness check passes on refreshed checked-in matrix and flags synthetic stale cells", () => {
  assert.equal(DEFAULT_STALENESS_DAYS, 90);
  assert.equal(ageInDays("2026-09-14", "2026-12-20"), 97);
  assert.equal(ageInDays("2026-12-20", "2026-12-20"), 0);

  // Checked-in matrix has 0 stale cells and passes strict --fail-on-stale
  const checkedInStale = findStaleCells(checkedInData, { maxAgeDays: 90 });
  assert.equal(checkedInStale.length, 0);
  assert.deepEqual(
    validateParityMatrix(checkedInData, { repoRoot: REPO_ROOT, failOnStale: true }),
    []
  );
  const res = runParityMatrix({ check: true, failOnStale: true });
  assert.equal(res.ok, true, res.errors.join("\n"));
  assert.equal(res.staleCells.length, 0);
  assert.equal(res.warnings.length, 0);

  // CLI --check --fail-on-stale exits 0 on refreshed checked-in matrix
  const out = execFileSync(
    process.execPath,
    [path.join(REPO_ROOT, "scripts", "check-parity-matrix.mjs"), "--check", "--fail-on-stale"],
    { encoding: "utf8", stdio: "pipe" }
  );
  assert.ok(out.includes("up to date"));

  // Synthetic stale cell is warned by default, rendered under ## Stale Cells, and rejected by failOnStale
  const synthetic = cloneCheckedIn();
  const target = synthetic.cells.find(
    (c) => c.tool_id === "devmap" && c.dimension_id === "embeddability"
  );
  target.verified_date = "2026-09-14";
  const stale = findStaleCells(synthetic, { maxAgeDays: 90, asOfDate: "2026-12-20" });
  assert.equal(stale.length, 1);
  assert.equal(stale[0].age_days, 97);
  assert.equal(findStaleCells(synthetic, { maxAgeDays: 120, asOfDate: "2026-12-20" }).length, 0);
  assert.deepEqual(validateParityMatrix(synthetic, { repoRoot: REPO_ROOT }), []);
  const strictErrs = validateParityMatrix(synthetic, {
    repoRoot: REPO_ROOT,
    failOnStale: true,
    maxAgeDays: 90,
    asOfDate: "2026-12-20",
  });
  assert.equal(strictErrs.length, 1);
  assert.ok(strictErrs[0].includes('stale "verified_date" 2026-09-14'));
  const staleMd = renderParityMatrixMarkdown(synthetic, { staleCells: stale, maxAgeDays: 90 });
  assert.ok(staleMd.includes("## Stale Cells"));
});

test("staleness check reports 0 stale cells on checked-in data and enforces --fail-on-stale when cells age past 90 days", () => {
  assert.equal(DEFAULT_STALENESS_DAYS, 90);
  assert.equal(ageInDays("2026-09-14", "2026-12-20"), 97);
  assert.equal(ageInDays("2026-12-20", "2026-12-20"), 0);

  // Checked-in devmap.json has 0 stale cells at the 90-day policy
  const checkedInStale = findStaleCells(checkedInData, { maxAgeDays: 90 });
  assert.equal(checkedInStale.length, 0);
  assert.deepEqual(validateParityMatrix(checkedInData, { repoRoot: REPO_ROOT, failOnStale: true }), []);

  // runParityMatrix --check --fail-on-stale passes cleanly on checked-in data
  const res = runParityMatrix({ check: true, failOnStale: true });
  assert.equal(res.ok, true, res.errors.join("\n"));
  assert.equal(res.staleCells.length, 0);
  assert.equal(res.warnings.length, 0);

  // CLI --check --fail-on-stale exits 0 on checked-in data
  const cliOut = execFileSync(
    process.execPath,
    [path.join(REPO_ROOT, "scripts", "check-parity-matrix.mjs"), "--check", "--fail-on-stale"],
    { encoding: "utf8", stdio: "pipe" }
  );
  assert.match(cliOut, /Parity matrix JSON is valid/);

  // Advancing asOfDate past 90 days triggers staleness detection and failOnStale errors
  const futureStale = findStaleCells(checkedInData, { maxAgeDays: 90, asOfDate: "2027-06-01" });
  assert.ok(futureStale.length > 0, "expected stale cells when asOfDate is 2027-06-01");
  const strictErrs = validateParityMatrix(checkedInData, {
    repoRoot: REPO_ROOT,
    failOnStale: true,
    maxAgeDays: 90,
    asOfDate: "2027-06-01",
  });
  assert.equal(strictErrs.length, futureStale.length);
  assert.ok(strictErrs.every((e) => e.includes('stale "verified_date"')));

  // Rendering with stale cells includes the ## Stale Cells section
  const agedData = structuredClone(checkedInData);
  agedData.updated_date = "2027-06-01";
  const agedMd = renderParityMatrixMarkdown(agedData, { maxAgeDays: 90 });
  assert.ok(agedMd.includes("## Stale Cells"));

  // CLI --check --fail-on-stale --as-of 2027-06-01 exits non-zero when cells age past 90 days
  assert.throws(
    () => {
      execFileSync(
        process.execPath,
        [
          path.join(REPO_ROOT, "scripts", "check-parity-matrix.mjs"),
          "--check",
          "--fail-on-stale",
          "--as-of",
          "2027-06-01",
        ],
        { encoding: "utf8", stdio: "pipe" }
      );
    },
    (err) => err.status === 1 && String(err.stderr).includes('stale "verified_date"')
  );
});

test("validation requires manifest_ref on every reproduced_run cell", () => {
  const data = cloneCheckedIn();
  const cell = data.cells.find(
    (c) => c.tool_id === "devmap" && c.dimension_id === "index_build_incremental_time"
  );
  assert.equal(cell.source_type, "reproduced_run");
  delete cell.manifest_ref;
  const errors = validateParityMatrix(data, { repoRoot: REPO_ROOT });
  assert.ok(
    errors.some((e) => e.includes("DevMap") && e.includes("manifest_ref")),
    `expected missing manifest_ref error, got: ${errors.join("; ")}`
  );
});

test("a verified cell needs a measured result from a verified oracle in the run it cites", () => {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "parity-measured-test-"));
  try {
    const rel = "benchmarks/results/competition/20261225-sample";
    const runDir = path.join(tmpDir, rel);
    fs.mkdirSync(runDir, { recursive: true });
    fs.writeFileSync(path.join(runDir, "REPORT.md"), "# Sample\n");
    fs.writeFileSync(path.join(runDir, "binaries.json"), JSON.stringify({ cbm: { version: "0.13.0", sha256: "b".repeat(64) } }));
    const writeRun = (cell, sha256) =>
      fs.writeFileSync(
        path.join(runDir, "summary.json"),
        JSON.stringify({
          mode: "accuracy",
          run_date: "2026-12-25",
          tools: ["cbm"],
          repositories: ["click"],
          cells: { "click/cbm/cli": cell },
          oracles: { click: [{ name: "scip-python", version: "0.6.8", sha256 }] },
        })
      );
    const data = cloneCheckedIn();
    for (const c of data.cells) {
      if (c.status === "verified" && !c.source_ref.startsWith("https://")) {
        c.source_ref = `${rel}/REPORT.md`;
        c.source_type = "public_doc";
        delete c.manifest_ref;
      }
    }
    const cell = data.cells.find((c) => c.tool_id === "codebase-memory-mcp" && c.dimension_id === "symbol_reference_accuracy");
    delete cell.verification_path;
    delete cell.blocker_reason;
    Object.assign(cell, {
      status: "verified",
      summary: "Sample accuracy",
      pinned_version: "0.13.0",
      verified_date: "2026-12-25",
      source_type: "reproduced_run",
      source_ref: `${rel}/REPORT.md`,
      manifest_ref: `${rel}/summary.json`,
    });
    const errorsNow = () => validateParityMatrix(data, { repoRoot: tmpDir }).join("; ");

    writeRun({ status: "measured", f1: 0.8 }, "a".repeat(64));
    assert.equal(errorsNow(), "");

    writeRun({ status: "partially_unverified", f1: null, unverified_cells: 27 }, "a".repeat(64));
    assert.match(errorsNow(), /codebase-memory-mcp.*no measured/);

    writeRun({ status: "measured", f1: 0.8 }, null);
    assert.match(errorsNow(), /indexer digest/);

    // An accuracy run holds no timings and no store sizes.
    writeRun({ status: "measured", f1: 0.8 }, "a".repeat(64));
    for (const dimension of ["store_size", "query_latency", "index_build_incremental_time"]) {
      const other = data.cells.find((c) => c.tool_id === "codebase-memory-mcp" && c.dimension_id === dimension);
      const before = { ...other };
      Object.assign(other, cell, { dimension_id: dimension });
      assert.match(errorsNow(), /no measured result/, dimension);
      for (const key of Object.keys(other)) delete other[key];
      Object.assign(other, before);
    }
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});

test("validation reads accuracy-harness manifests and refuses the SCIP run without an indexer digest", () => {
  const data = cloneCheckedIn();
  const scipCell = data.cells.find(
    (c) => c.tool_id === "devmap" && c.dimension_id === "symbol_reference_accuracy"
  );
  delete scipCell.verification_path;
  delete scipCell.blocker_reason;
  Object.assign(scipCell, {
    status: "verified",
    summary: "SCIP-verified caller accuracy: 0.457/1.000/0.627 direct, 0.667/1.000/0.800 interface (9 unverified cells)",
    pinned_version: "0.2.5",
    verified_date: "2026-12-18",
    source_type: "reproduced_run",
    source_ref: "benchmarks/results/competition/20261218-scip-accuracy/REPORT.md",
    manifest_ref: "benchmarks/results/competition/20261218-scip-accuracy/summary.json",
  });

  const impactCell = data.cells.find(
    (c) => c.tool_id === "devmap" && c.dimension_id === "impact_affected_test_recall"
  );
  Object.assign(impactCell, {
    status: "verified",
    summary: "devmap impact 33.2% micro recall (85.8% walk_incomplete); devmap blast 45.4% recall across 113 breaking PRs",
    pinned_version: "0.2.5",
    verified_date: "2026-12-17",
    source_type: "reproduced_run",
    source_ref: "benchmarks/results/accuracy/20261216-multirepo/REPORT.md",
    manifest_ref: "benchmarks/results/accuracy/20261216-multirepo/summary.json",
  });

  const errors = validateParityMatrix(data, { repoRoot: REPO_ROOT });
  const relevant = errors.filter(
    (e) =>
      e.includes("symbol_reference_accuracy") ||
      e.includes("impact_affected_test_recall")
  );
  assert.equal(relevant.length, 1);
  assert.match(relevant[0], /20261218-scip-accuracy.*indexer digest/);
});

test("non-applicable peer cells are classified as not_applicable and only runnable local impact gaps remain under accuracy_harness", () => {
  const nonApplicablePairs = [
    ["sourcegraph-scip", "symbol_reference_accuracy"],
    ["sourcegraph-scip", "impact_affected_test_recall"],
    ["semgrep", "symbol_reference_accuracy"],
    ["aider-repo-map", "symbol_reference_accuracy"],
    ["aider-repo-map", "impact_affected_test_recall"],
  ];

  for (const [toolId, dimId] of nonApplicablePairs) {
    const cell = checkedInData.cells.find(
      (c) => c.tool_id === toolId && c.dimension_id === dimId
    );
    assert.ok(cell, `expected cell ${toolId} x ${dimId}`);
    assert.equal(cell.status, "unverified", `expected ${toolId} x ${dimId} to be unverified`);
    assert.equal(
      cell.verification_path,
      "not_applicable",
      `expected ${toolId} x ${dimId} to use not_applicable, got ${cell.verification_path}`
    );
  }

  const accuracyHarnessCells = checkedInData.cells
    .filter((c) => c.status === "unverified" && c.verification_path === "accuracy_harness")
    .map((c) => `${c.tool_id}::${c.dimension_id}`)
    .sort();
  assert.deepEqual(accuracyHarnessCells, [
    "github-codeql::impact_affected_test_recall",
    "serena::impact_affected_test_recall",
  ]);

  const summary = computeUnverifiedSummary(checkedInData);
  assert.equal(summary.total, 11);
  assert.equal(summary.byPath.accuracy_harness, 2);
  assert.equal(summary.byPath.not_applicable, 9);
  assert.equal(summary.byPath.competition_bench ?? 0, 0);
});

test("checked-in devmap.json cites zero withdrawn 20261221-sixtool runs and validates 2026-12-25 languages_covered cells", () => {
  const raw = fs.readFileSync(DATA_PATH, "utf8");
  assert.ok(!raw.includes("20261221-sixtool"), "devmap.json must not reference 20261221-sixtool");

  const expectedVersions = {
    devmap: "0.2.5",
    codegraph: "1.6.7",
    "codebase-memory-mcp": "0.13.0",
    graphify: "0.9.133",
    gitnexus: "1.6.12",
  };
  for (const [toolId, version] of Object.entries(expectedVersions)) {
    const cell = checkedInData.cells.find(
      (c) => c.tool_id === toolId && c.dimension_id === "languages_covered"
    );
    assert.ok(cell, `expected languages_covered cell for ${toolId}`);
    assert.equal(cell.status, "verified");
    assert.equal(cell.source_type, "reproduced_run");
    assert.equal(cell.verified_date, "2026-12-25");
    assert.equal(cell.pinned_version, version);
    assert.equal(cell.source_ref, "benchmarks/results/accuracy/20261225-peer-impact/REPORT.md");
    assert.equal(cell.manifest_ref, "benchmarks/results/accuracy/20261225-peer-impact/summary.json");
  }

  // Verified 2026-12-25 SCIP-accuracy run (4 SHA-256 verified languages) is also accepted for languages_covered
  const scipBacked = cloneCheckedIn();
  const devmapLang = scipBacked.cells.find(
    (c) => c.tool_id === "devmap" && c.dimension_id === "languages_covered"
  );
  Object.assign(devmapLang, {
    verified_date: "2026-12-25",
    source_ref: "benchmarks/results/competition/20261225-peer-accuracy/REPORT.md",
    manifest_ref: "benchmarks/results/competition/20261225-peer-accuracy/summary.json",
  });
  assert.deepEqual(validateParityMatrix(scipBacked, { repoRoot: REPO_ROOT }), []);
});

test("validation rejects languages_covered cells citing 20261221-sixtool, 20261221-sixtool-accuracy, or single-language runs", () => {
  // 1. 20261221-sixtool delegates to withdrawn 20261221-sixtool-accuracy
  const sixtoolData = cloneCheckedIn();
  const sixtoolCell = sixtoolData.cells.find(
    (c) => c.tool_id === "devmap" && c.dimension_id === "languages_covered"
  );
  Object.assign(sixtoolCell, {
    pinned_version: "0.2.5",
    verified_date: "2026-12-21",
    source_type: "reproduced_run",
    source_ref: "benchmarks/results/competition/20261221-sixtool/REPORT.md",
    manifest_ref: "benchmarks/results/competition/20261221-sixtool/summary.json",
  });
  const sixtoolErrs = validateParityMatrix(sixtoolData, { repoRoot: REPO_ROOT });
  assert.ok(
    sixtoolErrs.some((e) => e.includes("languages_covered") && e.includes("withdrawn")),
    `expected withdrawn error for 20261221-sixtool, got: ${sixtoolErrs.join("; ")}`
  );

  // 2. 20261221-sixtool is also rejected on non-language dimensions because it delegates to a withdrawn run
  const sixtoolLatencyData = cloneCheckedIn();
  const sixtoolLatencyCell = sixtoolLatencyData.cells.find(
    (c) => c.tool_id === "codegraph" && c.dimension_id === "query_latency"
  );
  Object.assign(sixtoolLatencyCell, {
    pinned_version: "1.6.7",
    verified_date: "2026-12-21",
    source_type: "reproduced_run",
    source_ref: "benchmarks/results/competition/20261221-sixtool/REPORT.md",
    manifest_ref: "benchmarks/results/competition/20261221-sixtool/summary.json",
  });
  const sixtoolLatencyErrs = validateParityMatrix(sixtoolLatencyData, { repoRoot: REPO_ROOT });
  assert.ok(
    sixtoolLatencyErrs.some((e) => e.includes("query_latency") && e.includes("withdrawn")),
    `expected withdrawn delegation error for query_latency, got: ${sixtoolLatencyErrs.join("; ")}`
  );

  // 3. 20261221-sixtool-accuracy has no SHA-256 verified oracle digests
  const sixtoolAccData = cloneCheckedIn();
  const sixtoolAccCell = sixtoolAccData.cells.find(
    (c) => c.tool_id === "devmap" && c.dimension_id === "languages_covered"
  );
  Object.assign(sixtoolAccCell, {
    pinned_version: "0.2.5",
    verified_date: "2026-12-21",
    source_type: "reproduced_run",
    source_ref: "benchmarks/results/competition/20261221-sixtool-accuracy/REPORT.md",
    manifest_ref: "benchmarks/results/competition/20261221-sixtool-accuracy/summary.json",
  });
  const sixtoolAccErrs = validateParityMatrix(sixtoolAccData, { repoRoot: REPO_ROOT });
  assert.ok(
    sixtoolAccErrs.some((e) => e.includes("languages_covered") && e.includes("indexer digest")),
    `expected unverified oracle error for 20261221-sixtool-accuracy, got: ${sixtoolAccErrs.join("; ")}`
  );

  // 4. Non-withdrawn competition timing run (20261225-peer-stages) does not back languages_covered
  const stagesData = cloneCheckedIn();
  const stagesCell = stagesData.cells.find(
    (c) => c.tool_id === "devmap" && c.dimension_id === "languages_covered"
  );
  Object.assign(stagesCell, {
    pinned_version: "0.2.5",
    verified_date: "2026-12-25",
    source_type: "reproduced_run",
    source_ref: "benchmarks/results/competition/20261225-peer-stages/REPORT.md",
    manifest_ref: "benchmarks/results/competition/20261225-peer-stages/summary.json",
  });
  const stagesErrs = validateParityMatrix(stagesData, { repoRoot: REPO_ROOT });
  assert.ok(
    stagesErrs.some((e) => e.includes("languages_covered") && e.includes("multi-language")),
    `expected multi-language evidence error for timing run, got: ${stagesErrs.join("; ")}`
  );

  // 5. Synthetic single-language accuracy-harness run is rejected for languages_covered
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "parity-single-lang-test-"));
  try {
    const rel = "benchmarks/results/accuracy/20261225-single-lang";
    const runDir = path.join(tmpDir, rel);
    fs.mkdirSync(runDir, { recursive: true });
    fs.writeFileSync(path.join(runDir, "REPORT.md"), "# Single Lang\n");
    fs.writeFileSync(
      path.join(runDir, "summary.json"),
      JSON.stringify({
        schema_version: 1,
        run_id: "20261225-single-lang",
        run_date: "2026-12-25",
        tools: { devmap: { label: "DevMap", version: "0.2.5" } },
        provenance: {
          timestamp_utc: "2026-12-25T10:00:00Z",
          repositories: [{ name: "click", language: "python" }],
        },
        blast_radius: {
          cases: 10,
          overall: { devmap_impact: { cases: 10, micro_recall: 0.5 } },
          by_repo: { click: { devmap_impact: { cases: 10, micro_recall: 0.5 } } },
        },
      })
    );
    const singleLangData = cloneCheckedIn();
    for (const c of singleLangData.cells) {
      if (c.status === "verified" && !c.source_ref.startsWith("https://")) {
        c.source_ref = `${rel}/REPORT.md`;
        c.source_type = "public_doc";
        delete c.manifest_ref;
      }
    }
    const target = singleLangData.cells.find(
      (c) => c.tool_id === "devmap" && c.dimension_id === "languages_covered"
    );
    Object.assign(target, {
      pinned_version: "0.2.5",
      verified_date: "2026-12-25",
      source_type: "reproduced_run",
      source_ref: `${rel}/REPORT.md`,
      manifest_ref: `${rel}/summary.json`,
    });
    const singleLangErrs = validateParityMatrix(singleLangData, { repoRoot: tmpDir });
    assert.ok(
      singleLangErrs.some((e) => e.includes("languages_covered") && e.includes("only 1 language")),
      `expected single-language error, got: ${singleLangErrs.join("; ")}`
    );
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});

test("validation requires measured blast_radius results for impact_affected_test_recall cells", () => {
  // 1. A competition timing manifest without blast_radius is rejected
  const noBlastData = cloneCheckedIn();
  const devmapImpact = noBlastData.cells.find(
    (c) => c.tool_id === "devmap" && c.dimension_id === "impact_affected_test_recall"
  );
  Object.assign(devmapImpact, {
    pinned_version: "0.2.5",
    verified_date: "2026-12-25",
    source_type: "reproduced_run",
    source_ref: "benchmarks/results/competition/20261225-peer-stages/REPORT.md",
    manifest_ref: "benchmarks/results/competition/20261225-peer-stages/summary.json",
  });
  const noBlastErrs = validateParityMatrix(noBlastData, { repoRoot: REPO_ROOT });
  assert.ok(
    noBlastErrs.some((e) => e.includes("impact_affected_test_recall") && e.includes("blast_radius")),
    `expected missing blast_radius error, got: ${noBlastErrs.join("; ")}`
  );

  // 2. An accuracy-harness manifest missing blast_radius for a specific tool is rejected
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "parity-impact-missing-tool-"));
  try {
    const rel = "benchmarks/results/accuracy/20261225-no-peer";
    const runDir = path.join(tmpDir, rel);
    fs.mkdirSync(runDir, { recursive: true });
    fs.writeFileSync(path.join(runDir, "REPORT.md"), "# Impact\n");
    fs.writeFileSync(
      path.join(runDir, "summary.json"),
      JSON.stringify({
        schema_version: 1,
        run_id: "20261225-no-peer",
        run_date: "2026-12-25",
        tools: {
          devmap: { label: "DevMap", version: "0.2.5" },
          codegraph: { label: "CodeGraph", version: "1.6.7" },
        },
        provenance: {
          timestamp_utc: "2026-12-25T10:00:00Z",
          repositories: [
            { name: "click", language: "python" },
            { name: "zap", language: "go" },
          ],
        },
        blast_radius: {
          cases: 20,
          overall: { devmap_impact: { cases: 20, micro_recall: 0.5 } },
          by_repo: {
            click: { devmap_impact: { cases: 10, micro_recall: 0.5 } },
            zap: { devmap_impact: { cases: 10, micro_recall: 0.5 } },
          },
        },
      })
    );

    const data = cloneCheckedIn();
    for (const c of data.cells) {
      if (c.status === "verified" && !c.source_ref.startsWith("https://")) {
        c.source_ref = `${rel}/REPORT.md`;
        c.source_type = "public_doc";
        delete c.manifest_ref;
      }
    }
    const cgImpact = data.cells.find(
      (c) => c.tool_id === "codegraph" && c.dimension_id === "impact_affected_test_recall"
    );
    Object.assign(cgImpact, {
      status: "verified",
      summary: "Unmeasured peer impact",
      pinned_version: "1.6.7",
      verified_date: "2026-12-25",
      source_type: "reproduced_run",
      source_ref: `${rel}/REPORT.md`,
      manifest_ref: `${rel}/summary.json`,
    });
    const missingPeerErrs = validateParityMatrix(data, { repoRoot: tmpDir });
    assert.ok(
      missingPeerErrs.some(
        (e) => e.includes("CodeGraph") && e.includes("impact_affected_test_recall") && e.includes("blast_radius")
      ),
      `expected missing peer blast_radius error, got: ${missingPeerErrs.join("; ")}`
    );
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});
