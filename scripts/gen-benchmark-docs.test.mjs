import { describe, it } from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

import {
  COMPETITION_DIR,
  REPO_ROOT,
  assertSameSession,
  discoverRuns,
  formatPrimaryWithSpread,
  formatSpread,
  loadRunManifest,
  replaceGeneratedBlock,
  run,
  validateComparisonClaims,
  validateManifest,
} from "./gen-benchmark-docs.mjs";

function makeValidManifest(overrides = {}) {
  return {
    schema_version: 1,
    run_id: "20261201-sample",
    run_date: "2026-12-01",
    session_id: "20261201-sample",
    title: "Sample run",
    report_path: "REPORT.md",
    raw_paths: ["measure.jsonl", "provenance.json"],
    host: "Test Host",
    repeat_count: 3,
    interleaved: true,
    primary_statistic: "min",
    tools: {
      devmap: { label: "DevMap", version: "0.2.5" },
      orbit: { label: "Orbit", version: "0.163.0" },
    },
    corpora: [{ name: "DevPrism", commit: "abcdef12", files: 900 }],
    metrics: [
      {
        corpus: "DevPrism",
        stage: "cold",
        tool: "devmap",
        unit: "s",
        n: 3,
        min: 0.8,
        median: 0.85,
        max: 0.9,
      },
    ],
    ...overrides,
  };
}

describe("validateManifest", () => {
  it("accepts a valid canonical v1 manifest", () => {
    const valid = makeValidManifest();
    assert.deepEqual(validateManifest(valid), valid);
  });

  it("rejects missing required fields and invalid dates", () => {
    assert.throws(() => validateManifest(makeValidManifest({ run_date: "12/01/2026" })), /YYYY-MM-DD/);
    assert.throws(() => validateManifest(makeValidManifest({ interleaved: "yes" })), /interleaved/);
    assert.throws(() => validateManifest(makeValidManifest({ repeat_count: 0 })), /repeat_count/);
    assert.throws(() => validateManifest(makeValidManifest({ metrics: [] })), /metrics must be a non-empty/);
  });

  it("rejects metrics that violate min <= median <= max", () => {
    assert.throws(
      () =>
        validateManifest(
          makeValidManifest({
            metrics: [
              { corpus: "DevPrism", stage: "cold", tool: "devmap", unit: "s", n: 3, min: 1.2, median: 0.9, max: 1.5 },
            ],
          })
        ),
      /min <= median <= max/
    );
  });
});

describe("formatSpread and formatPrimaryWithSpread", () => {
  it("formats min / median / max spreads deterministically", () => {
    assert.equal(formatSpread({ min: 0.83, median: 0.84, max: 0.9, unit: "s" }, 2), "0.83 / 0.84 / 0.90 s");
    assert.equal(formatSpread({ min: 7.75, median: 7.81, max: 7.89, unit: "B_instr" }, 2), "7.75 / 7.81 / 7.89 B");
    assert.equal(
      formatPrimaryWithSpread({ min: 0.48, median: 0.48, max: 0.5, unit: "s" }, 2, true, "min"),
      "**0.48 s** (med 0.48, max 0.50)"
    );
    assert.equal(
      formatPrimaryWithSpread({ min: 149.6, median: 153.6, max: 166.0, unit: "ms" }, 1, true, "median"),
      "**153.6 ms** (min 149.6, max 166.0)"
    );
  });
});

describe("assertSameSession", () => {
  it("passes when all items belong to one session and corpus set", () => {
    const a = makeValidManifest({ session_id: "sess-1" });
    const b = makeValidManifest({ session_id: "sess-1" });
    assert.doesNotThrow(() => assertSameSession([a, b]));
  });

  it("refuses to mix separate benchmark sessions into one comparison table", () => {
    const a = makeValidManifest({ session_id: "20260914-v0.2.2" });
    const b = makeValidManifest({ session_id: "20261105-orbit" });
    assert.throws(() => assertSameSession([a, b]), /separate benchmark sessions/);
  });

  it("refuses to mix different corpus sets into one comparison table", () => {
    const a = makeValidManifest({ session_id: "s1", corpora: [{ name: "DevPrism" }] });
    const b = makeValidManifest({ session_id: "s1", corpora: [{ name: "DevPrism" }, { name: "scholarlm" }] });
    assert.throws(() => assertSameSession([a, b]), /different corpus sets/);
  });
});

describe("committed artifacts and replaceGeneratedBlock", () => {
  it("loads 20260914-v0.2.2, 20261105-orbit, and 20261119-orbit runs cleanly", () => {
    const runs = discoverRuns(COMPETITION_DIR);
    const ids = runs.map((r) => r.run_id);
    assert.ok(ids.includes("20261119-orbit"), "expected 20261119-orbit");
    assert.ok(ids.includes("20261105-orbit"), "expected 20261105-orbit");
    assert.ok(ids.includes("20260914-v0.2.2"), "expected 20260914-v0.2.2");

    const orbit = loadRunManifest(path.join(COMPETITION_DIR, "20261105-orbit"));
    assert.equal(orbit.repeat_count, 5);
    assert.equal(orbit.interleaved, true);
    assert.equal(orbit.corpora.length, 5);
  });

  it("replaces generated blocks and errors on missing or duplicate markers", () => {
    const src = "before\n<!-- BEGIN GENERATED: x -->\nold\n<!-- END GENERATED: x -->\nafter\n";
    const out = replaceGeneratedBlock(src, "x", "new line");
    assert.equal(out, "before\n<!-- BEGIN GENERATED: x -->\nnew line\n<!-- END GENERATED: x -->\nafter\n");
    assert.throws(() => replaceGeneratedBlock("no markers", "x", "new"), /Missing start marker/);
  });
});

describe("drift detection (--check)", () => {
  it("passes against the committed DevCouncil checkout", () => {
    const res = run({ check: true, repoRoot: REPO_ROOT });
    assert.equal(res.ok, true, res.message);
    assert.deepEqual(res.drifted, []);
  });

  it("fails when a generated block is hand-edited or when a new manifest is added without regenerating", () => {
    const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "dc-bench-docs-"));
    try {
      // Copy minimal tree: 4 doc targets + competition manifests
      for (const rel of [
        "README.md",
        "docs/devmap/comparison.md",
        "docs/devmap/README.md",
        "benchmarks/results/competition/README.md",
        "benchmarks/results/competition/20260914-v0.2.2/summary.json",
        "benchmarks/results/competition/20260914-v0.2.2/comparison.json",
        "benchmarks/results/competition/20261105-orbit/summary.json",
        "benchmarks/results/competition/20261119-orbit/summary.json",
      ]) {
        const dst = path.join(tmp, rel);
        fs.mkdirSync(path.dirname(dst), { recursive: true });
        fs.copyFileSync(path.join(REPO_ROOT, rel), dst);
      }

      // Seed clean fixture and verify --check passes
      run({ check: false, repoRoot: tmp });
      assert.equal(run({ check: true, repoRoot: tmp }).ok, true);

      // 1. Hand-edit a generated block in README.md -> check fails
      const readmePath = path.join(tmp, "README.md");
      const origReadme = fs.readFileSync(readmePath, "utf8");
      fs.writeFileSync(readmePath, origReadme.replace("4/5 cold indexes", "5/5 cold indexes"), "utf8");
      const editedRes = run({ check: true, repoRoot: tmp });
      assert.equal(editedRes.ok, false);
      assert.ok(editedRes.drifted.includes("README.md"));

      // Restore README.md
      fs.writeFileSync(readmePath, origReadme, "utf8");
      assert.equal(run({ check: true, repoRoot: tmp }).ok, true);

      // 2. Commit a new v1 manifest without regenerating -> competition/README.md drifts
      const newRunDir = path.join(tmp, "benchmarks/results/competition/20261201-future");
      fs.mkdirSync(newRunDir, { recursive: true });
      fs.writeFileSync(
        path.join(newRunDir, "summary.json"),
        JSON.stringify(makeValidManifest({ run_id: "20261201-future", session_id: "20261201-future" }), null, 2)
      );
      const newManifestRes = run({ check: true, repoRoot: tmp });
      assert.equal(newManifestRes.ok, false);
      assert.ok(newManifestRes.drifted.includes("benchmarks/results/competition/README.md"));
    } finally {
      fs.rmSync(tmp, { recursive: true, force: true });
    }
  });
});

describe("validateComparisonClaims", () => {
  it("passes cleanly on all four committed benchmark docs", () => {
    for (const rel of [
      "README.md",
      "docs/devmap/comparison.md",
      "docs/devmap/README.md",
      "benchmarks/results/competition/README.md",
    ]) {
      const content = fs.readFileSync(path.join(REPO_ROOT, rel), "utf8");
      const violations = validateComparisonClaims(content, rel);
      assert.deepEqual(violations, [], `Expected zero violations in ${rel}, got: ${JSON.stringify(violations)}`);
    }
  });

  it("flags unsourced DevCouncil competitor matrix rows with file and line numbers", () => {
    const doc = [
      "# Comparison",
      "",
      "| Dimension | CodeGraph | GitNexus | Graphify | Gortex | codebase-memory-mcp | CBM | Orbit | **DevMap** |",
      "|---|---|---|---|---|---|---|---|---|",
      "| **Incremental** | Fast edits. | Rebuilds graph. | AST only. | Resident daemon. | Persistent MCP. | CLI mode. | Rust binary. | **SQLite** |",
      "| **Verified** | Behavior unverified. | Docs ([link](https://example.com/gitnexus), 2026-11-05). | Unverified. | Unverified. | Unverified. | Unverified. | Unverified. | **SQLite** |",
      "| **Undated** | See [docs](https://example.com/codegraph) without date. | Unverified. | Unverified. | Unverified. | Unverified. | Unverified. | Unverified. | **SQLite** |",
    ].join("\n");

    const violations = validateComparisonClaims(doc, "docs/devmap/comparison.md");
    assert.equal(violations.length, 8);
    assert.equal(violations[0].file, "docs/devmap/comparison.md");
    assert.equal(violations[0].line, 5);
    assert.equal(violations[0].rule, "unsourced-competitor-claim");
    assert.equal(violations[6].line, 5);
    assert.equal(violations[7].line, 7);
    assert.equal(violations[7].rule, "unsourced-competitor-claim");
  });

  it("flags unbacked speedup, percentage, latency, and zero-allocation claims outside generated blocks", () => {
    const doc = [
      "# Notes",
      "DevMap indexed cold 1.64× faster than CodeGraph.",
      "Unchanged refresh is 12% slower on the smallest corpus.",
      "Cold start achieves 45 ms startup latency on macOS.",
      "Our renderer uses zero-allocation diffing (0 bytes on idle ticks).",
      "Backed speedup: 1.64× faster per benchmarks/results/competition/20260914-v0.2.2/summary.json.",
      "Backed latency: 45 ms startup latency per summary.json.",
      "Architecture note: 857 files, 10,193 symbols, 33,789 edges.",
    ].join("\n");

    const violations = validateComparisonClaims(doc, "docs/devmap/comparison.md");
    assert.deepEqual(
      violations.map((v) => ({ line: v.line, rule: v.rule })),
      [
        { line: 2, rule: "unbacked-performance-claim" },
        { line: 3, rule: "unbacked-performance-claim" },
        { line: 4, rule: "unbacked-performance-claim" },
        { line: 5, rule: "unbacked-performance-claim" },
      ]
    );
  });

  it("ignores claims inside generated blocks and fenced code blocks while preserving line numbers", () => {
    const doc = [
      "<!-- BEGIN GENERATED: devmap-comparison-summary -->",
      "DevMap indexed 16.7× faster with 45 ms startup latency inside generated block.",
      "<!-- END GENERATED: devmap-comparison-summary -->",
      "```bash",
      "# 10x faster and 12 ms startup latency inside fenced code block",
      "echo 'zero-allocation'",
      "```",
      "~~~text",
      "39× faster inside tilde fence",
      "~~~",
      "Line 11 prose: 15 ms startup latency outside blocks.",
    ].join("\n");

    const violations = validateComparisonClaims(doc, "docs/devmap/comparison.md");
    assert.equal(violations.length, 1);
    assert.equal(violations[0].file, "docs/devmap/comparison.md");
    assert.equal(violations[0].line, 11);
    assert.equal(violations[0].rule, "unbacked-performance-claim");
  });

  it("fails run({ check: true }) when an unbacked claim or unsourced competitor row is introduced", () => {
    const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "dc-claim-lint-"));
    try {
      for (const rel of [
        "README.md",
        "docs/devmap/comparison.md",
        "docs/devmap/README.md",
        "benchmarks/results/competition/README.md",
        "benchmarks/results/competition/20260914-v0.2.2/summary.json",
        "benchmarks/results/competition/20260914-v0.2.2/comparison.json",
        "benchmarks/results/competition/20261105-orbit/summary.json",
        "benchmarks/results/competition/20261119-orbit/summary.json",
      ]) {
        const dst = path.join(tmp, rel);
        fs.mkdirSync(path.dirname(dst), { recursive: true });
        fs.copyFileSync(path.join(REPO_ROOT, rel), dst);
      }

      run({ check: false, repoRoot: tmp });
      const cleanRes = run({ check: true, repoRoot: tmp });
      assert.equal(cleanRes.ok, true, cleanRes.message);
      assert.deepEqual(cleanRes.violations, []);

      // 1. Inject an unbacked speedup claim into docs/devmap/comparison.md
      const compPath = path.join(tmp, "docs/devmap/comparison.md");
      const origComp = fs.readFileSync(compPath, "utf8");
      fs.writeFileSync(compPath, `${origComp}\nDevMap is 10x faster than competitors.\n`, "utf8");

      const perfRes = run({ check: true, repoRoot: tmp });
      assert.equal(perfRes.ok, false);
      assert.equal(perfRes.violations.length, 1);
      assert.match(perfRes.message, /docs\/devmap\/comparison\.md:\d+: \[unbacked-performance-claim\]/);

      // 2. Restore comparison.md and inject an unsourced competitor table into docs/devmap/README.md
      fs.writeFileSync(compPath, origComp, "utf8");
      const devmapReadmePath = path.join(tmp, "docs/devmap/README.md");
      const origDevmapReadme = fs.readFileSync(devmapReadmePath, "utf8");
      fs.writeFileSync(
        devmapReadmePath,
        `${origDevmapReadme}\n| Dimension | CodeGraph | Orbit | DevMap |\n|---|---|---|---|\n| **Speed** | Claims without source. | More claims without source. | **SQLite** |\n`,
        "utf8"
      );

      const rowRes = run({ check: true, repoRoot: tmp });
      assert.equal(rowRes.ok, false);
      assert.equal(rowRes.violations.length, 2);
      assert.match(rowRes.message, /docs\/devmap\/README\.md:\d+: \[unsourced-competitor-claim\]/);
    } finally {
      fs.rmSync(tmp, { recursive: true, force: true });
    }
  });
});
