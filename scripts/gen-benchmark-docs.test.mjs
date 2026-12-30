import { describe, it } from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

import {
  COMPETITION_DIR,
  PRE_GATE_V022_DISCLAIMER,
  REPO_ROOT,
  assertSameSession,
  discoverGatedRuns,
  discoverRuns,
  formatPrimaryWithSpread,
  formatSpread,
  hasVerifiedOracle,
  loadRunManifest,
  renderComparisonSummaryBlock,
  renderDevmapReadmeBlock,
  renderNoiseGatedLatencyBlock,
  renderPeerStagesBlock,
  renderReadmeSummaryBlock,
  renderScipAccuracyBlock,
  renderV022AbSummaryBlock,
  renderV022HeadlinesBlock,
  replaceGeneratedBlock,
  run,
  validateComparisonClaims,
  validateManifest,
  findLargePeerStagesRun,
  findSmallPeerStagesRun,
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
        "benchmarks/results/prgate/REPORT.md",
        "benchmarks/results/competition/20260914-v0.2.2/summary.json",
        "benchmarks/results/competition/20260914-v0.2.2/comparison.json",
        "benchmarks/results/competition/20260914-v0.2.2/ab-measurements.jsonl",
        "benchmarks/results/competition/20260914-v0.2.2/query-ab.jsonl",
        "benchmarks/results/competition/20261105-orbit/summary.json",
        "benchmarks/results/competition/20261119-orbit/summary.json",
        "benchmarks/results/competition/20261221-sixtool/summary.json",
        "benchmarks/results/competition/20261221-sixtool-latency/summary.json",
        "benchmarks/results/competition/20261221-sixtool-accuracy/summary.json",
        "benchmarks/results/competition/20261225-peer-accuracy/summary.json",
        "benchmarks/results/competition/20261225-peer-stages/summary.json",
        "benchmarks/results/accuracy/20261216-multirepo/REPORT.md",
        "benchmarks/results/accuracy/20261216-multirepo/summary.json",
        "benchmarks/results/accuracy/20261221-multirepo/REPORT.md",
        "benchmarks/results/accuracy/20261221-multirepo/summary.json",
        "benchmarks/results/accuracy/20261222-exp-receiver-suspects-fusion/REPORT.md",
        "benchmarks/results/accuracy/20261222-exp-receiver-suspects-fusion/summary.json",
        "benchmarks/results/accuracy/20261225-peer-impact/REPORT.md",
        "benchmarks/results/accuracy/20261225-peer-impact/summary.json",
        "benchmarks/results/accuracy/20261225-peer-impact/blast_cases.json",
        "benchmarks/results/accuracy/20261225-peer-impact/measurements.jsonl",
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

describe("gated SCIP accuracy and noise-gated latency blocks", () => {
  it("discovers committed gated accuracy and latency runs", () => {
    const gated = discoverGatedRuns(COMPETITION_DIR);
    const accuracy = gated.find((r) => r.mode === "accuracy");
    const latency = gated.find((r) => r.mode === "latency");
    assert.ok(accuracy, "expected a committed SCIP accuracy run");
    assert.ok(latency, "expected a committed noise-gated latency run");
  });

  it("renders SCIP accuracy cells including not_supported without pending placeholders", () => {
    const rendered = renderScipAccuracyBlock({
      run_id: "20261218-scip-accuracy",
      run_date: "2026-12-18",
      session_id: "20261218-scip-accuracy",
      report_path: "REPORT.md",
      repositories: ["devcouncil"],
      tools: ["devmap", "semgrep"],
      skipped_tools: ["codegraph"],
      cells: {
        "devcouncil/devmap/cli": {
          status: "verified",
          unverified_cells: 0,
          by_stratum: {
            direct: { precision: 0.9, recall: 1.0, f1: 0.947, symbols: 10, unverified_cells: 0 },
            namesake: { precision: 0.5, recall: 0.5, f1: 0.5, symbols: 2, unverified_cells: 0 },
            interface: { precision: 0.8, recall: 1.0, f1: 0.889, symbols: 4, unverified_cells: 0 },
          },
        },
        "devcouncil/semgrep/mcp": {
          status: "not_supported",
          unverified_cells: 0,
        },
      },
    });
    assert.match(rendered, /\*\*DevMap\*\* \| CLI \| 0\.900 \/ 1\.000 \/ 0\.947/);
    assert.match(rendered, /Semgrep \| MCP \| not supported \| not supported \| not supported \| 0/);
    assert.doesNotMatch(rendered, /pending/i);
  });

  it("does not count an accuracy run whose oracle names no indexer binary", () => {
    const committed = discoverGatedRuns(COMPETITION_DIR).find((r) => r.run_id === "20261221-sixtool-accuracy");
    assert.equal(hasVerifiedOracle(committed), false);
    const oracle = [{ name: "scip-python", version: "0.6.8", sha256: "a".repeat(64) }];
    assert.equal(hasVerifiedOracle({ repositories: ["click"], oracles: { click: oracle } }), true);
    assert.equal(hasVerifiedOracle({ repositories: ["click", "zap"], oracles: { click: oracle } }), false);
  });

  it("names whichever tool did best in the headline and pools accuracy over repositories", () => {
    const metric = (corpus, stage, tool, min, extra = {}) => ({ corpus, stage, tool, unit: "s", n: 3, min, median: min, max: min, ...extra });
    const stages = makeValidManifest({
      run_id: "20991231-peer-stages",
      run_date: "2099-12-31",
      tools: { devmap: { label: "DevMap", version: "1" }, gortex: { label: "Gortex", version: "2" } },
      corpora: [{ name: "click", commit: "abc", files: 10 }, { name: "zap", commit: "def", files: 20 }],
      metrics: [
        metric("click", "cold", "devmap", 2, { store_mib: 5 }),
        metric("click", "cold", "gortex", 1, { store_mib: 9 }),
        metric("zap", "cold", "devmap", 3),
        metric("zap", "cold", "gortex", 4),
      ],
    });
    const cell = (expected, returned, hits, unverified) => ({
      status: "verified", expected, returned, true_positives: hits, symbols: 5, unverified_cells: unverified, by_stratum: {},
    });
    const accuracy = {
      run_id: "20991231-peer-accuracy",
      run_date: "2099-12-31",
      session_id: "20991231-peer-accuracy",
      report_path: "REPORT.md",
      repositories: ["click", "zap"],
      tools: ["devmap", "gortex"],
      cells: {
        "click/devmap/cli": cell(4, 8, 4, 0),
        "zap/devmap/cli": cell(6, 2, 2, 1),
        "click/gortex/mcp": cell(4, 4, 4, 0),
        "zap/gortex/mcp": { ...cell(0, 0, 0, 5) },
        "click/graphify/cli": cell(4, 3, 0, 0),
      },
    };
    const runs = [stages, ...discoverRuns()];
    for (const render of [renderReadmeSummaryBlock, renderComparisonSummaryBlock]) {
      const text = render(runs, "base", { latestAccuracy: accuracy });
      assert.match(text, /cold index: DevMap on 1, Gortex on 1/);
      assert.match(text, /Smallest store: DevMap on 1/);
      assert.match(text, /Gortex 1\.000 \(5 of 10 symbols unverified\), DevMap 0\.600 \(1 of 10/);
      assert.match(text, /Graphify 0\.000/); // All wrong is a score, not a gap.
    }
    const table = renderPeerStagesBlock(runs, "base");
    assert.match(table, /### click \(10 files\)/);
    assert.match(table, /\| Gortex \| 1\.00 \(1\.00, 1\.00\) \| — \|/);
    assert.match(renderScipAccuracyBlock(accuracy, "base"), /\*\*DevMap\*\* \| CLI \| 0\.600 \| 0\.600 \| 0\.600 \| 1\/10/);
  });

  it("renders noise-gated latency comparisons with CI, MDE, load gate, and verdict", () => {
    const rendered = renderNoiseGatedLatencyBlock({
      run_id: "20261218-noise-gated-latency",
      run_date: "2026-12-18",
      session_id: "20261218-noise-gated-latency",
      report_path: "REPORT.md",
      repositories: ["devcouncil_scripts"],
      arms: ["devmap", "devmap_b"],
      skipped_arms: ["codegraph"],
      noise_floor: { status: "calibrated", mde_ms: 21.88, mde_pct: 5.99 },
      load_gate: { max_load: 8.0, rounds_rejected: 0, passed: true },
      comparisons: {
        "devmap_b_vs_devmap/edit": {
          verdict: "indistinguishable",
          reason: "ci_crosses_zero",
          delta_ms: -6.12,
          ci95_delta_ms: [-26.35, 9.4],
          noise_floor_mde_ms: 21.88,
        },
      },
    });
    assert.match(rendered, /devmap_b vs devmap \| `edit` \| -6\.1 \| \[-26\.4, 9\.4\] \| 21\.9 \| passed/);
    assert.match(rendered, /\*\*indistinguishable\*\* \(`ci_crosses_zero`\)/);
    assert.doesNotMatch(rendered, /pending/i);
  });
});

describe("historical v0.2.2 generated block renderers", () => {
  it("renders v0.2.2 A/B summary and headlines deterministically with pre-gate disclaimers", () => {
    const v022 = loadRunManifest(path.join(COMPETITION_DIR, "20260914-v0.2.2"));

    const abBlock = renderV022AbSummaryBlock(v022, "../../benchmarks/results/competition");
    assert.ok(abBlock.includes(PRE_GATE_V022_DISCLAIMER), "expected pre-gate disclaimer in A/B block");
    assert.match(abBlock, /1\.14–1\.40× faster/);
    assert.match(abBlock, /1\.37× faster.*`scholarlm`/);
    assert.match(abBlock, /16–19% smaller/);
    assert.match(abBlock, /\+12\.5% slower.*`DevPrism`/);
    assert.match(abBlock, /ab-measurements\.jsonl/);

    const headlinesBlock = renderV022HeadlinesBlock(v022, ".");
    assert.ok(headlinesBlock.includes(PRE_GATE_V022_DISCLAIMER), "expected pre-gate disclaimer in headlines block");
    assert.match(headlinesBlock, /1\.14–1\.40× faster/);
    assert.match(headlinesBlock, /1458 MiB vs 1725 MiB/);
    assert.match(headlinesBlock, /CodeGraph won one-file edits on \*\*4\/4 corpora\*\*/);
  });
});

describe("validateComparisonClaims", () => {
  it("passes cleanly on all four committed benchmark documentation files", () => {
    for (const rel of [
      "README.md",
      "docs/devmap/comparison.md",
      "docs/devmap/README.md",
      "benchmarks/results/competition/README.md",
    ]) {
      const content = fs.readFileSync(path.join(REPO_ROOT, rel), "utf8");
      const violations = validateComparisonClaims(content, rel, { repoRoot: REPO_ROOT });
      assert.deepEqual(violations, [], `Expected zero violations in ${rel}, got: ${JSON.stringify(violations)}`);
    }
  });

  it("flags unbacked speedup and latency claims outside generated blocks and fenced code blocks", () => {
    const doc = [
      "# Notes",
      "DevMap indexed cold 1.64× faster than CodeGraph.",
      "Cold start latency is 12 ms on macOS.",
      "Our parser uses zero-allocation diff rendering.",
      "<!-- BEGIN GENERATED: devmap-v022-ab-summary -->",
      "Inside generated block: 16.7× faster and 12 ms latency.",
      "<!-- END GENERATED: devmap-v022-ab-summary -->",
      "```bash",
      "# Inside fenced code block: 39x faster and 9.4 s cold",
      "```",
      "Backed claim: 1.40× faster cold index per [summary.json](../../benchmarks/results/competition/20260914-v0.2.2/summary.json).",
      "Backed report claim: 45 ms latency per [REPORT.md](../../benchmarks/results/competition/20260914-v0.2.2/REPORT.md).",
    ].join("\n");

    const violations = validateComparisonClaims(doc, "docs/devmap/comparison.md", { repoRoot: REPO_ROOT });
    assert.deepEqual(
      violations.map((v) => ({ line: v.line, rule: v.rule })),
      [
        { line: 2, rule: "unbacked-performance-claim" },
        { line: 3, rule: "unbacked-performance-claim" },
        { line: 4, rule: "unbacked-performance-claim" },
      ]
    );
  });

  it("rejects numeric claims whose relative manifest or report link does not exist on disk", () => {
    const doc = [
      "Claim with missing summary: 2.5× faster per [summary.json](../../benchmarks/results/competition/20990101-missing/summary.json).",
      "Claim with missing report: 15 ms latency per [REPORT.md](../../benchmarks/results/competition/20990101-missing/REPORT.md).",
    ].join("\n");

    const violations = validateComparisonClaims(doc, "docs/devmap/comparison.md", { repoRoot: REPO_ROOT });
    assert.equal(violations.length, 2);
    assert.equal(violations[0].line, 1);
    assert.equal(violations[0].rule, "broken-manifest-link");
    assert.match(violations[0].message, /20990101-missing\/summary\.json/);
    assert.equal(violations[1].line, 2);
    assert.equal(violations[1].rule, "broken-manifest-link");
    assert.match(violations[1].message, /20990101-missing\/REPORT\.md/);
  });

  it("rejects unsourced competitor table rows outside generated blocks unless dated URL or unverified is present", () => {
    const doc = [
      "| Dimension | CodeGraph | GitNexus | **DevMap** |",
      "|---|---|---|---|",
      "| **Incremental** | Fast local sync. | Full re-index only. | **Content-hashed** |",
      "| **Local** | Local mode unverified. | Docs ([repo](https://github.com/abhigyanpatwari/GitNexus), 2026-09-14). | **Local SQLite** |",
      "| **Undated** | Behavior unverified. | See [repo](https://github.com/abhigyanpatwari/GitNexus) without date. | **Local SQLite** |",
    ].join("\n");

    const violations = validateComparisonClaims(doc, "docs/devmap/comparison.md", { repoRoot: REPO_ROOT });
    assert.deepEqual(
      violations.map((v) => ({ line: v.line, rule: v.rule })),
      [
        { line: 3, rule: "unsourced-competitor-claim" },
        { line: 3, rule: "unsourced-competitor-claim" },
        { line: 5, rule: "unsourced-competitor-claim" },
      ]
    );
  });

  it("fails run({ check: true }) when an unbacked claim or broken manifest link is introduced", () => {
    const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "dc-claim-lint-"));
    try {
      for (const rel of [
        "README.md",
        "docs/devmap/comparison.md",
        "docs/devmap/README.md",
        "benchmarks/results/competition/README.md",
        "benchmarks/results/prgate/REPORT.md",
        "benchmarks/results/competition/20260914-v0.2.2/summary.json",
        "benchmarks/results/competition/20260914-v0.2.2/comparison.json",
        "benchmarks/results/competition/20260914-v0.2.2/ab-measurements.jsonl",
        "benchmarks/results/competition/20260914-v0.2.2/query-ab.jsonl",
        "benchmarks/results/competition/20261105-orbit/summary.json",
        "benchmarks/results/competition/20261119-orbit/summary.json",
        "benchmarks/results/competition/20261221-sixtool/summary.json",
        "benchmarks/results/competition/20261221-sixtool-latency/summary.json",
        "benchmarks/results/competition/20261221-sixtool-accuracy/summary.json",
        "benchmarks/results/competition/20261225-peer-accuracy/summary.json",
        "benchmarks/results/competition/20261225-peer-stages/summary.json",
        "benchmarks/results/accuracy/20261216-multirepo/REPORT.md",
        "benchmarks/results/accuracy/20261216-multirepo/summary.json",
        "benchmarks/results/accuracy/20261221-multirepo/REPORT.md",
        "benchmarks/results/accuracy/20261221-multirepo/summary.json",
        "benchmarks/results/accuracy/20261222-exp-receiver-suspects-fusion/REPORT.md",
        "benchmarks/results/accuracy/20261222-exp-receiver-suspects-fusion/summary.json",
        "benchmarks/results/accuracy/20261225-peer-impact/REPORT.md",
        "benchmarks/results/accuracy/20261225-peer-impact/summary.json",
        "benchmarks/results/accuracy/20261225-peer-impact/blast_cases.json",
        "benchmarks/results/accuracy/20261225-peer-impact/measurements.jsonl",
      ]) {
        const dst = path.join(tmp, rel);
        fs.mkdirSync(path.dirname(dst), { recursive: true });
        fs.copyFileSync(path.join(REPO_ROOT, rel), dst);
      }

      run({ check: false, repoRoot: tmp });
      assert.equal(run({ check: true, repoRoot: tmp }).ok, true);

      const compPath = path.join(tmp, "docs/devmap/comparison.md");
      const origComp = fs.readFileSync(compPath, "utf8");

      // 1. Unbacked speedup claim
      fs.writeFileSync(compPath, `${origComp}\nDevMap is 5.0× faster than competitors.\n`, "utf8");
      const unbackedRes = run({ check: true, repoRoot: tmp });
      assert.equal(unbackedRes.ok, false);
      assert.match(unbackedRes.message, /docs\/devmap\/comparison\.md:\d+: \[unbacked-performance-claim\]/);

      // 2. Broken manifest link
      fs.writeFileSync(
        compPath,
        `${origComp}\nDevMap is 5.0× faster per [summary.json](../../benchmarks/results/competition/does-not-exist/summary.json).\n`,
        "utf8"
      );
      const brokenRes = run({ check: true, repoRoot: tmp });
      assert.equal(brokenRes.ok, false);
      assert.match(brokenRes.message, /docs\/devmap\/comparison\.md:\d+: \[broken-manifest-link\]/);
    } finally {
      fs.rmSync(tmp, { recursive: true, force: true });
    }
  });

  it("rejects pre-gate and stale (>90d) runs in active summary blocks", () => {
    const doc = [
      "<!-- BEGIN GENERATED: benchmark-summary -->",
      "- **2026-09-14 — DevMap 0.2.2 vs five tools:** Raw data: [REPORT.md](benchmarks/results/competition/20260914-v0.2.2/REPORT.md).",
      "- **2026-11-05 — DevMap 0.2.5 vs Orbit:** Raw data: [REPORT.md](benchmarks/results/competition/20261105-orbit/REPORT.md).",
      "<!-- END GENERATED: benchmark-summary -->",
      "<!-- BEGIN GENERATED: devmap-v022-indexing -->",
      "- Historical archive reference: [REPORT.md](benchmarks/results/competition/20260914-v0.2.2/REPORT.md).",
      "<!-- END GENERATED: devmap-v022-indexing -->",
    ].join("\n");

    const violations = validateComparisonClaims(doc, "README.md", {
      repoRoot: REPO_ROOT,
      asOfDate: "2026-12-21",
      maxAgeDays: 90,
    });
    assert.deepEqual(
      violations.map((v) => ({ line: v.line, rule: v.rule })),
      [
        { line: 2, rule: "pre-gate-active-claim" },
        { line: 2, rule: "stale-benchmark-run" },
      ]
    );

    // When asOfDate advances past 90 days from 2026-11-05, 20261105-orbit also becomes stale.
    const futureViolations = validateComparisonClaims(doc, "README.md", {
      repoRoot: REPO_ROOT,
      asOfDate: "2027-02-15",
      maxAgeDays: 90,
    });
    assert.ok(
      futureViolations.some((v) => v.line === 3 && v.rule === "stale-benchmark-run"),
      `Expected 20261105-orbit to be flagged stale on 2027-02-15, got: ${JSON.stringify(futureViolations)}`
    );
  });

  it("rejects superseded accuracy run links and contradicted regression-suspects pass claims", () => {
    const doc = [
      "In our [multi-repo accuracy benchmark](benchmarks/results/accuracy/20261214-multirepo/REPORT.md), **Regression suspects",
      "passed** against `git blame` recency (85.5% vs 81.8% Hit@5).",
      "| Which commit? *(passed vs `git blame` recency; [report](benchmarks/results/accuracy/20261214-multirepo/REPORT.md))* | `devmap suspects` |",
    ].join("\n");

    const violations = validateComparisonClaims(doc, "README.md", {
      repoRoot: REPO_ROOT,
      asOfDate: "2026-12-21",
    });
    assert.deepEqual(
      violations.map((v) => ({ line: v.line, rule: v.rule })),
      [
        { line: 1, rule: "superseded-accuracy-run" },
        { line: 1, rule: "superseded-accuracy-verdict" },
        { line: 3, rule: "superseded-accuracy-run" },
        { line: 3, rule: "superseded-accuracy-verdict" },
      ]
    );
  });
});

describe("dual-tier peer_stages discovery and headlines", () => {
  it("validates optional corpus_tier and devmap_store_schema while keeping legacy manifests valid", () => {
    const small = makeValidManifest({ corpus_tier: "small", devmap_store_schema: 48 });
    assert.deepEqual(validateManifest(small), small);
    const large = makeValidManifest({ corpus_tier: "large", devmap_store_schema: 48 });
    assert.deepEqual(validateManifest(large), large);
    assert.throws(() => validateManifest(makeValidManifest({ corpus_tier: "medium" })), /corpus_tier/);
    assert.throws(() => validateManifest(makeValidManifest({ devmap_store_schema: 0 })), /devmap_store_schema/);
    assert.throws(() => validateManifest(makeValidManifest({ devmap_store_schema: "48" })), /devmap_store_schema/);
  });

  it("discovers newest small-tier and large-tier peer_stages runs and falls back to 20261224-parity-refresh", () => {
    const allRuns = discoverRuns(COMPETITION_DIR);
    const smallOnlyRuns = allRuns.filter(
      (r) => r.corpus_tier !== "large" && !r.run_id.endsWith("-peer-stages-large")
    );
    const small = findSmallPeerStagesRun(smallOnlyRuns);
    const fallbackLarge = findLargePeerStagesRun(smallOnlyRuns);
    assert.ok(small, "expected a small-tier peer_stages run");
    assert.equal(fallbackLarge?.run_id, "20261224-parity-refresh");

    const syntheticLarge = makeValidManifest({
      run_id: "20261230-peer-stages-large",
      run_date: "2026-12-30",
      session_id: "20261230-peer-stages-large",
      corpus_tier: "large",
      devmap_store_schema: 48,
      corpora: [{ name: "DevCouncil", commit: "abcdef12", files: 5000 }],
      tools: {
        devmap: { label: "DevMap", version: "devmap 0.2.5 (store schema 48, build abcdef12)" },
        codegraph: { label: "CodeGraph", version: "1.6.7" },
      },
      metrics: [
        { corpus: "DevCouncil", stage: "cold", tool: "devmap", unit: "s", n: 2, min: 20.1, median: 20.5, max: 21.0, store_mib: 410, peak_rss_mib: 1600 },
        { corpus: "DevCouncil", stage: "cold", tool: "codegraph", unit: "s", n: 2, min: 35.0, median: 35.5, max: 36.0, store_mib: 320, peak_rss_mib: 3400 },
        { corpus: "DevCouncil", stage: "edit", tool: "devmap", unit: "ms", n: 2, min: 4500, median: 4600, max: 4700 },
        { corpus: "DevCouncil", stage: "edit", tool: "codegraph", unit: "ms", n: 2, min: 750, median: 760, max: 770 },
      ],
    });
    const withLarge = [syntheticLarge, ...smallOnlyRuns];
    assert.equal(findLargePeerStagesRun(withLarge)?.run_id, "20261230-peer-stages-large");

    const readmeFallback = renderReadmeSummaryBlock(smallOnlyRuns, "benchmarks/results/competition");
    assert.match(readmeFallback, /20261224-parity-refresh/);
    assert.match(readmeFallback, /DevCouncil/);

    const readmeBoth = renderReadmeSummaryBlock(withLarge, "benchmarks/results/competition");
    assert.match(readmeBoth, /20261230-peer-stages-large/);
    assert.match(readmeBoth, new RegExp(small.run_id));

    const compBoth = renderComparisonSummaryBlock(withLarge, "../../benchmarks/results/competition");
    assert.match(compBoth, /20261230-peer-stages-large/);
    assert.match(compBoth, new RegExp(small.run_id));

    const devmapReadmeBoth = renderDevmapReadmeBlock(withLarge, "../../benchmarks/results/competition");
    assert.match(devmapReadmeBoth, /20261230-peer-stages-large/);
    assert.match(devmapReadmeBoth, new RegExp(small.run_id));

    const stagesBlock = renderPeerStagesBlock(withLarge, "../../benchmarks/results/competition");
    assert.match(stagesBlock, /20261230-peer-stages-large/);
    assert.match(stagesBlock, new RegExp(small.session_id));
  });
});
