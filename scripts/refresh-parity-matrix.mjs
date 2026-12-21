#!/usr/bin/env node
/**
 * Automated DevMap parity matrix refresh script.
 *
 * Installs pinned, free open-source local_graph peer releases with SHA-256
 * verification, runs interleaved benchmarks into a new dated directory under
 * benchmarks/results/competition/, normalizes the run into a canonical v1
 * summary.json + REPORT.md, updates docs/parity/devmap.json (DevMap self-cells
 * and all 5 local_graph peers), and regenerates docs/parity/devmap.md and
 * docs/devmap/comparison.md.
 *
 * Zero third-party dependencies (Node.js built-ins only).
 */

import crypto from "node:crypto";
import { execFileSync, spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { countMcpTools, readSchemaVersions } from "./check-docs-drift.mjs";
import {
  DATA_PATH,
  REPO_ROOT,
  isValidIsoDate,
  runParityMatrix,
} from "./check-parity-matrix.mjs";
import { validateManifest } from "./gen-benchmark-docs.mjs";

const __filename = fileURLToPath(import.meta.url);

export const PINNED_PEERS = {
  codegraph: {
    toolId: "codegraph",
    benchKey: "codegraph",
    label: "CodeGraph",
    version: "1.6.0",
    tag: "v1.6.0",
    installType: "tarball",
    binaryName: "codegraph",
    url: "https://github.com/colbymchenry/codegraph/releases/download/v1.6.0/codegraph-linux-x64.tar.gz",
    sha256: "de3391f79ed42622d937e6cd5b7642a7ea8bb7d1473607e80b879ba73ef216b0",
    sourceUrl: "https://github.com/colbymchenry/codegraph/releases/tag/v1.6.0",
  },
  "codebase-memory-mcp": {
    toolId: "codebase-memory-mcp",
    benchKey: "cbm",
    label: "codebase-memory-mcp",
    version: "0.10.8",
    tag: "v0.10.8",
    installType: "tarball",
    binaryName: "codebase-memory-mcp",
    url: "https://github.com/DeusData/codebase-memory-mcp/releases/download/v0.10.8/codebase-memory-mcp-linux-amd64-portable.tar.gz",
    sha256: "6eef49652bc0c7820f43114125044d40bf7f4d97c11b2592f6b0f6a307702325",
    sourceUrl: "https://github.com/DeusData/codebase-memory-mcp/releases/tag/v0.10.8",
  },
  graphify: {
    toolId: "graphify",
    benchKey: "graphify",
    label: "Graphify",
    version: "0.9.59",
    tag: "0.9.59",
    installType: "pypi_wheel",
    binaryName: "graphify",
    url: "https://files.pythonhosted.org/packages/46/0d/f0751c567c14c047f17f884ae628759242b634eb1603b1ddd5905e5390a8/graphifyy-0.9.59-py3-none-any.whl",
    sha256: "c7c4625c70a61fdb386d27920976c4f9a3824bc841da796cd819165e0213a540",
    sourceUrl: "https://pypi.org/project/graphifyy/0.9.59/",
  },
  gitnexus: {
    toolId: "gitnexus",
    benchKey: "gitnexus",
    label: "GitNexus",
    version: "1.6.9",
    tag: "v1.6.9",
    installType: "npm_tarball",
    binaryName: "gitnexus",
    url: "https://registry.npmjs.org/gitnexus/-/gitnexus-1.6.9.tgz",
    sha256: "43292fbeedd5b57b6259a03ac1ec24d672b5ccfeb94558ed02aec874aa825db3",
    sourceUrl: "https://github.com/abhigyanpatwari/GitNexus/releases/tag/v1.6.9",
  },
  gortex: {
    toolId: "gortex",
    benchKey: "gortex",
    label: "Gortex",
    version: "0.64.3",
    tag: "v0.64.3",
    installType: "tarball",
    binaryName: "gortex",
    url: "https://github.com/zzet/gortex/releases/download/v0.64.3/gortex_linux_amd64.tar.gz",
    sha256: "0c68a6f0702d2555169707528a50bb67fc75bc058493df30b02abf1dab54b85e",
    sourceUrl: "https://github.com/zzet/gortex/releases/tag/v0.64.3",
  },
};

export const BENCH_KEY_TO_TOOL_ID = {
  devmap: "devmap",
  codegraph: "codegraph",
  cbm: "codebase-memory-mcp",
  "codebase-memory-mcp": "codebase-memory-mcp",
  graphify: "graphify",
  gitnexus: "gitnexus",
  gortex: "gortex",
};

/**
 * Computes the SHA-256 hex digest of a file.
 * @param {string} filePath
 * @returns {string}
 */
export function sha256File(filePath) {
  const hash = crypto.createHash("sha256");
  hash.update(fs.readFileSync(filePath));
  return hash.digest("hex");
}

/**
 * Extracts a clean semver/tag string from a verbose CLI version banner.
 * @param {string} raw
 * @returns {string}
 */
export function normalizeVersion(raw) {
  const trimmed = String(raw ?? "").trim();
  const banner = /^[a-z0-9._-]+\s+(v?\d+\.\d+(?:\.\d+)?(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?)(?:\s|$)/i.exec(
    trimmed
  );
  const token = banner ? banner[1] : trimmed;
  return token.replace(/^v(?=\d)/i, "");
}

/**
 * Parses the count of linked tree-sitter grammars from rust/fuzz/README.md.
 * @param {string} fuzzReadmeText
 * @returns {number}
 */
export function parseLinkedGrammarCount(fuzzReadmeText) {
  const match = /\ball\s+(\d+)\s+linked\s+C\/C\+\+\s+grammars\b/i.exec(fuzzReadmeText) ??
    /\ball\s+(\d+)\s+tree-sitter\s+C\/C\+\+\s+grammars\b/i.exec(fuzzReadmeText);
  if (!match) {
    throw new Error("Could not parse linked tree-sitter grammar count from rust/fuzz/README.md");
  }
  return Number(match[1]);
}

/**
 * Builds and validates a canonical v1 competition manifest object.
 * @param {{
 *   runId: string,
 *   runDate: string,
 *   title: string,
 *   host: string,
 *   repeatCount: number,
 *   interleaved: boolean,
 *   primaryStatistic?: "min" | "median",
 *   rawPaths?: string[],
 *   tools: Record<string, any>,
 *   corpora: Array<Record<string, any>>,
 *   metrics: Array<Record<string, any>>,
 *   accuracy?: Record<string, any>,
 *   loadGate?: Record<string, any>,
 * }} opts
 */
export function buildCanonicalManifest(opts) {
  const manifest = {
    schema_version: 1,
    run_id: opts.runId,
    run_date: opts.runDate,
    session_id: opts.runId,
    title: opts.title,
    report_path: "REPORT.md",
    raw_paths: opts.rawPaths ?? ["summary.json", "binaries.json"],
    host: opts.host,
    repeat_count: opts.repeatCount,
    interleaved: opts.interleaved,
    primary_statistic: opts.primaryStatistic ?? "min",
    tools: opts.tools,
    corpora: opts.corpora,
    metrics: opts.metrics,
  };
  if (opts.accuracy) {
    manifest.accuracy = opts.accuracy;
  }
  if (opts.loadGate) {
    manifest.load_gate = opts.loadGate;
  }
  validateManifest(manifest, opts.runId);
  return manifest;
}

/**
 * Formats a timing metric value with unit.
 * @param {Record<string, any> | undefined} metric
 * @returns {string}
 */
function fmtMetric(metric) {
  if (!metric) return "—";
  const d = metric.unit === "ms" ? 1 : 2;
  return `${metric.min.toFixed(d)} ${metric.unit} (med ${metric.median.toFixed(d)}, max ${metric.max.toFixed(d)})`;
}

/**
 * Deterministically renders REPORT.md for a parity-refresh competition run.
 * @param {Record<string, any>} manifest
 * @returns {string}
 */
export function renderCompetitionReport(manifest) {
  const lines = [
    `# DevMap Parity Refresh Benchmark Run (\`${manifest.run_id}\`)`,
    "",
    `- **Date:** ${manifest.run_date}`,
    `- **Title:** ${manifest.title}`,
    `- **Host:** ${manifest.host}`,
    `- **Repeats:** ${manifest.repeat_count} (${manifest.interleaved ? "interleaved" : "sequential"}, primary statistic: \`${manifest.primary_statistic}\`)`,
  ];

  if (manifest.load_gate) {
    lines.push(
      `- **Load gate:** max 1m load \`${manifest.load_gate.max_load}\` (passed: \`${manifest.load_gate.passed}\`, observed range: \`[${manifest.load_gate.min_load?.toFixed?.(2) ?? "?"}, ${manifest.load_gate.max_observed_load?.toFixed?.(2) ?? "?"}]\`)`
    );
  }

  lines.push("", "## Tool Versions & Binary Digests (SHA-256)", "");
  lines.push("| Tool | Label | Version | Interface | SHA-256 |");
  lines.push("|---|---|---|---|---|");
  for (const [key, info] of Object.entries(manifest.tools)) {
    lines.push(
      `| \`${key}\` | ${info.label} | \`${info.version}\` | ${info.interface ?? "CLI"} | \`${info.sha256 ?? "n/a"}\` |`
    );
  }

  lines.push("", "## Corpora", "");
  lines.push("| Repository | Commit | Files |");
  lines.push("|---|---|---:|");
  for (const c of manifest.corpora) {
    lines.push(`| ${c.name} | \`${c.commit ?? "HEAD"}\` | ${c.files ?? "—"} |`);
  }

  const byKey = new Map();
  for (const m of manifest.metrics) {
    byKey.set(`${m.corpus}::${m.tool}::${m.stage}`, m);
  }

  lines.push("", "## Timing, Query Latency, Store Size & Peak RSS", "");
  lines.push("| Corpus | Tool | Cold Build | Unchanged Refresh | 1-File Edit | Query Search | Store (MiB) | Peak RSS (MiB) |");
  lines.push("|---|---|---|---|---|---|---:|---:|");
  for (const c of manifest.corpora) {
    for (const [toolKey, info] of Object.entries(manifest.tools)) {
      const cold = byKey.get(`${c.name}::${toolKey}::cold`);
      const refresh = byKey.get(`${c.name}::${toolKey}::refresh`);
      const edit = byKey.get(`${c.name}::${toolKey}::edit`);
      const qSearch = byKey.get(`${c.name}::${toolKey}::query_search`);
      const storeMib =
        cold && typeof cold.store_mib === "number"
          ? cold.store_mib > 0 && cold.store_mib < 1
            ? cold.store_mib.toFixed(1)
            : `${Math.round(cold.store_mib)}`
          : "—";
      const rssMib = cold && typeof cold.peak_rss_mib === "number" ? `${Math.round(cold.peak_rss_mib)}` : "—";
      lines.push(
        `| ${c.name} | ${info.label} | ${fmtMetric(cold)} | ${fmtMetric(refresh)} | ${fmtMetric(edit)} | ${fmtMetric(qSearch)} | ${storeMib} | ${rssMib} |`
      );
    }
  }

  if (manifest.accuracy && Object.keys(manifest.accuracy).length > 0) {
    lines.push("", "## Fixture Symbol & Edit Visibility Checks", "");
    lines.push("| Tool | Definitions | Edit Visibility | Languages Benchmarked |");
    lines.push("|---|---:|---:|---|");
    for (const [toolKey, acc] of Object.entries(manifest.accuracy)) {
      const label = manifest.tools[toolKey]?.label ?? toolKey;
      const langs = Array.isArray(acc.languages) ? acc.languages.join(", ") : "—";
      lines.push(
        `| ${label} | ${acc.defs_passed ?? 0}/${acc.defs_total ?? 0} | ${acc.edit_passed ?? 0}/${acc.edit_total ?? 0} | ${langs} |`
      );
    }
  }

  lines.push("", "## Artifacts", "");
  for (const p of manifest.raw_paths) {
    lines.push(`- \`${p}\``);
  }
  lines.push("");
  return lines.join("\n");
}

/**
 * Formats a single peer's timing summary sentence from canonical manifest metrics.
 */
function buildTimingSummary(metrics, corpusName, toolKey, repeatCount, extraNote = "") {
  const find = (stage) => metrics.find((m) => m.corpus === corpusName && m.tool === toolKey && m.stage === stage);
  const cold = find("cold");
  const refresh = find("refresh");
  const edit = find("edit");
  const parts = [];
  if (cold) parts.push(`${cold.min.toFixed(2)} s cold`);
  if (refresh) parts.push(`${refresh.min.toFixed(2)} s unchanged refresh`);
  if (edit) parts.push(`${edit.min.toFixed(2)} s 1-file edit`);
  if (parts.length === 0) return null;
  const noteParts = [];
  if (extraNote) noteParts.push(extraNote);
  noteParts.push(`min of ${cold?.n ?? repeatCount}`);
  return `${parts.join(", ")} on ${corpusName} (${noteParts.join("; ")})`;
}

/**
 * Formats a query latency summary sentence from canonical manifest metrics.
 */
function buildQuerySummary(metrics, corpusName, toolKey, extraNote = "") {
  const search = metrics.find((m) => m.corpus === corpusName && m.tool === toolKey && m.stage === "query_search");
  const callers = metrics.find((m) => m.corpus === corpusName && m.tool === toolKey && m.stage === "query_callers");
  const parts = [];
  if (search) parts.push(`${search.min.toFixed(1)}-${search.max.toFixed(1)} ms search (med ${search.median.toFixed(1)} ms)`);
  if (callers) parts.push(`${callers.min.toFixed(1)}-${callers.max.toFixed(1)} ms callers (med ${callers.median.toFixed(1)} ms)`);
  if (parts.length === 0) return null;
  const suffix = extraNote ? ` (${extraNote})` : "";
  return `${parts.join(", ")} on ${corpusName}${suffix}`;
}

/**
 * Pure updater that refreshes docs/parity/devmap.json from a new competition
 * run manifest, live DevMap repo sources, 20261218-scip-accuracy, and
 * 20261216-multirepo.
 *
 * @param {Record<string, any>} currentData
 * @param {{
 *   competitionManifest: Record<string, any>,
 *   competitionRunDirRel: string,
 *   scipSummary?: Record<string, any> | null,
 *   scipRunDirRel?: string,
 *   scipDate?: string,
 *   accuracySummary?: Record<string, any> | null,
 *   accuracyRunDirRel?: string,
 *   accuracyDate?: string,
 *   schemas: { devmapStoreCurrent: number, devmapStoreMinReader: number },
 *   mcpToolCount: number,
 *   linkedGrammars: number,
 *   updatedDate: string,
 * }} inputs
 * @returns {Record<string, any>}
 */
export function refreshParityMatrixData(currentData, inputs) {
  const doc = structuredClone(currentData);
  const {
    competitionManifest,
    competitionRunDirRel,
    scipSummary,
    scipRunDirRel = "benchmarks/results/competition/20261218-scip-accuracy",
    scipDate = "2026-12-18",
    accuracySummary,
    accuracyRunDirRel = "benchmarks/results/accuracy/20261216-multirepo",
    accuracyDate = "2026-12-17",
    schemas,
    mcpToolCount,
    linkedGrammars,
    updatedDate,
  } = inputs;

  if (!isValidIsoDate(updatedDate)) {
    throw new Error(`Invalid updatedDate: ${updatedDate}`);
  }

  doc.updated_date = updatedDate;

  const findCell = (toolId, dimId) =>
    doc.cells.find((c) => c.tool_id === toolId && c.dimension_id === dimId);

  const reportRef = `${competitionRunDirRel}/REPORT.md`;
  const manifestRef = `${competitionRunDirRel}/summary.json`;
  const runDate = competitionManifest.run_date;
  const primaryCorpus = competitionManifest.corpora?.[0]?.name ?? "DevCouncil";
  const primaryFiles = competitionManifest.corpora?.[0]?.files;
  const devmapTool = competitionManifest.tools?.devmap;
  const devmapVersion = devmapTool ? normalizeVersion(devmapTool.version) : "0.2.5";

  // 1. DevMap self-cells
  const devmapLangs = findCell("devmap", "languages_covered");
  if (devmapLangs) {
    Object.assign(devmapLangs, {
      status: "verified",
      summary: `${linkedGrammars} linked tree-sitter C/C++ grammars (Rust, Go, TypeScript, Python, Swift, and 28 additional languages)`,
      pinned_version: devmapVersion,
      verified_date: updatedDate,
      source_type: "public_doc",
      source_ref: "rust/fuzz/README.md",
    });
    delete devmapLangs.manifest_ref;
    delete devmapLangs.verification_path;
    delete devmapLangs.blocker_reason;
  }

  if (scipSummary) {
    const cli = scipSummary.cells?.["devcouncil/devmap/cli"];
    const direct = cli?.by_stratum?.direct;
    const iface = cli?.by_stratum?.interface;
    const scipCell = findCell("devmap", "symbol_reference_accuracy");
    if (scipCell && cli) {
      const directStr = direct
        ? `${direct.precision.toFixed(3)}/${direct.recall.toFixed(3)}/${direct.f1.toFixed(3)} direct`
        : "";
      const ifaceStr = iface
        ? `${iface.precision.toFixed(3)}/${iface.recall.toFixed(3)}/${iface.f1.toFixed(3)} interface`
        : "";
      const unverified = cli.unverified_cells ?? 0;
      Object.assign(scipCell, {
        status: "verified",
        summary: `SCIP-verified caller accuracy (CLI & MCP): ${directStr}, ${ifaceStr} P/R/F1 (${unverified} unverified cells on DevCouncil oracle)`,
        pinned_version: devmapVersion,
        verified_date: scipDate,
        source_type: "reproduced_run",
        source_ref: `${scipRunDirRel}/REPORT.md`,
        manifest_ref: `${scipRunDirRel}/summary.json`,
      });
    }
  }

  if (accuracySummary) {
    const impact = accuracySummary.blast_radius?.overall?.devmap_impact;
    const blast = accuracySummary.blast_radius?.overall?.devmap_blast;
    const cases = accuracySummary.blast_radius?.cases ?? 113;
    const impactCell = findCell("devmap", "impact_affected_test_recall");
    if (impactCell && impact && blast) {
      const impactRecall = (impact.micro_recall * 100).toFixed(1);
      const walkInc = (impact.walk_incomplete_rate * 100).toFixed(1);
      const blastRecall = (blast.micro_recall * 100).toFixed(1);
      Object.assign(impactCell, {
        status: "verified",
        summary: `devmap impact ${impactRecall}% micro recall (${walkInc}% walk_incomplete); devmap blast ${blastRecall}% recall across ${cases} breaking PRs (ripgrep, zap, zod)`,
        pinned_version: devmapVersion,
        verified_date: accuracyDate,
        source_type: "reproduced_run",
        source_ref: `${accuracyRunDirRel}/REPORT.md`,
        manifest_ref: `${accuracyRunDirRel}/summary.json`,
      });
    }
  }

  const devmapMcp = findCell("devmap", "mcp_tool_coverage");
  if (devmapMcp) {
    Object.assign(devmapMcp, {
      status: "verified",
      summary: `${mcpToolCount} native MCP tools served via devmap mcp over stdio`,
      pinned_version: devmapVersion,
      verified_date: updatedDate,
      source_type: "public_doc",
      source_ref: "docs/STACK.md",
    });
    delete devmapMcp.manifest_ref;
  }

  const devmapEmbed = findCell("devmap", "embeddability");
  if (devmapEmbed) {
    devmapEmbed.pinned_version = devmapVersion;
    devmapEmbed.verified_date = updatedDate;
  }

  // DevMap benchmark-backed cells from the new schema-45 run
  if (devmapTool) {
    const schemaNote = primaryFiles
      ? `schema ${schemas.devmapStoreCurrent}, ${primaryFiles.toLocaleString("en-US")} files`
      : `schema ${schemas.devmapStoreCurrent}`;
    const timingSummary = buildTimingSummary(
      competitionManifest.metrics,
      primaryCorpus,
      "devmap",
      competitionManifest.repeat_count,
      schemaNote
    );
    if (timingSummary) {
      const cell = findCell("devmap", "index_build_incremental_time");
      if (cell) {
        Object.assign(cell, {
          status: "verified",
          summary: timingSummary,
          pinned_version: devmapVersion,
          verified_date: runDate,
          source_type: "reproduced_run",
          source_ref: reportRef,
          manifest_ref: manifestRef,
        });
      }
    }

    const querySummary = buildQuerySummary(
      competitionManifest.metrics,
      primaryCorpus,
      "devmap",
      `schema ${schemas.devmapStoreCurrent}, CLI`
    );
    if (querySummary) {
      const cell = findCell("devmap", "query_latency");
      if (cell) {
        Object.assign(cell, {
          status: "verified",
          summary: querySummary,
          pinned_version: devmapVersion,
          verified_date: runDate,
          source_type: "reproduced_run",
          source_ref: reportRef,
          manifest_ref: manifestRef,
        });
      }
    }

    const coldDevmap = competitionManifest.metrics.find(
      (m) => m.corpus === primaryCorpus && m.tool === "devmap" && m.stage === "cold"
    );
    if (coldDevmap && typeof coldDevmap.store_mib === "number") {
      const cell = findCell("devmap", "store_size");
      if (cell) {
        const fmtStore =
          coldDevmap.store_mib > 0 && coldDevmap.store_mib < 1
            ? coldDevmap.store_mib.toFixed(1)
            : `${Math.round(coldDevmap.store_mib)}`;
        Object.assign(cell, {
          status: "verified",
          summary: `${fmtStore} MiB SQLite store on ${primaryCorpus} (schema ${schemas.devmapStoreCurrent})`,
          pinned_version: devmapVersion,
          verified_date: runDate,
          source_type: "reproduced_run",
          source_ref: reportRef,
          manifest_ref: manifestRef,
        });
      }
    }

    if (coldDevmap && typeof coldDevmap.peak_rss_mib === "number") {
      const cell = findCell("devmap", "install_footprint");
      if (cell) {
        Object.assign(cell, {
          status: "verified",
          summary: `Single native devmap binary; ${Math.round(coldDevmap.peak_rss_mib).toLocaleString("en-US")} MiB cold peak RSS on ${primaryCorpus} (schema ${schemas.devmapStoreCurrent})`,
          pinned_version: devmapVersion,
          verified_date: runDate,
          source_type: "reproduced_run",
          source_ref: reportRef,
          manifest_ref: manifestRef,
        });
      }
    }
  }

  // 2. Refresh all 5 local_graph peers from the new competition manifest
  for (const [benchKey, toolInfo] of Object.entries(competitionManifest.tools)) {
    const toolId = BENCH_KEY_TO_TOOL_ID[benchKey];
    if (!toolId || toolId === "devmap") continue;
    const pinnedVersion = normalizeVersion(toolInfo.version);
    const acc = competitionManifest.accuracy?.[benchKey] ?? competitionManifest.accuracy?.[toolId];

    // languages_covered
    const langCell = findCell(toolId, "languages_covered");
    if (langCell) {
      const langs = Array.isArray(acc?.languages) && acc.languages.length > 0
        ? acc.languages.join(", ")
        : "Rust, Go, TypeScript, and Python";
      Object.assign(langCell, {
        status: "verified",
        summary: `${langs} benchmarked on ${primaryCorpus} (${toolInfo.interface ?? "CLI"})`,
        pinned_version: pinnedVersion,
        verified_date: runDate,
        source_type: "reproduced_run",
        source_ref: reportRef,
        manifest_ref: manifestRef,
      });
      delete langCell.verification_path;
      delete langCell.blocker_reason;
    }

    // symbol_reference_accuracy
    const symCell = findCell(toolId, "symbol_reference_accuracy");
    if (symCell) {
      const accSummary = acc
        ? `${acc.defs_passed}/${acc.defs_total} fixture definitions, ${acc.edit_passed}/${acc.edit_total} edit visibility checks on ${primaryCorpus}`
        : `Benchmarked on ${primaryCorpus} fixture suite`;
      Object.assign(symCell, {
        status: "verified",
        summary: accSummary,
        pinned_version: pinnedVersion,
        verified_date: runDate,
        source_type: "reproduced_run",
        source_ref: reportRef,
        manifest_ref: manifestRef,
      });
      delete symCell.verification_path;
      delete symCell.blocker_reason;
    }

    // index_build_incremental_time
    const timingSummary = buildTimingSummary(
      competitionManifest.metrics,
      primaryCorpus,
      benchKey,
      competitionManifest.repeat_count,
      toolInfo.interface ?? ""
    );
    if (timingSummary) {
      const cell = findCell(toolId, "index_build_incremental_time");
      if (cell) {
        Object.assign(cell, {
          status: "verified",
          summary: timingSummary,
          pinned_version: pinnedVersion,
          verified_date: runDate,
          source_type: "reproduced_run",
          source_ref: reportRef,
          manifest_ref: manifestRef,
        });
        delete cell.verification_path;
        delete cell.blocker_reason;
      }
    }

    // query_latency
    const querySummary = buildQuerySummary(
      competitionManifest.metrics,
      primaryCorpus,
      benchKey,
      toolInfo.interface ?? "CLI"
    );
    if (querySummary) {
      const cell = findCell(toolId, "query_latency");
      if (cell) {
        Object.assign(cell, {
          status: "verified",
          summary: querySummary,
          pinned_version: pinnedVersion,
          verified_date: runDate,
          source_type: "reproduced_run",
          source_ref: reportRef,
          manifest_ref: manifestRef,
        });
        delete cell.verification_path;
        delete cell.blocker_reason;
      }
    }

    // store_size
    const coldMetric = competitionManifest.metrics.find(
      (m) => m.corpus === primaryCorpus && m.tool === benchKey && m.stage === "cold"
    );
    if (coldMetric && typeof coldMetric.store_mib === "number") {
      const cell = findCell(toolId, "store_size");
      if (cell) {
        const fmtStore =
          coldMetric.store_mib > 0 && coldMetric.store_mib < 1
            ? coldMetric.store_mib.toFixed(1)
            : `${Math.round(coldMetric.store_mib)}`;
        Object.assign(cell, {
          status: "verified",
          summary: `${fmtStore} MiB on ${primaryCorpus}`,
          pinned_version: pinnedVersion,
          verified_date: runDate,
          source_type: "reproduced_run",
          source_ref: reportRef,
          manifest_ref: manifestRef,
        });
        delete cell.verification_path;
        delete cell.blocker_reason;
      }
    }

    // install_footprint: update reproduced_run cells (preserve public_doc cells for daemon/non-CLI-comparable peers)
    const footprintCell = findCell(toolId, "install_footprint");
    if (
      footprintCell &&
      footprintCell.source_type === "reproduced_run" &&
      coldMetric &&
      typeof coldMetric.peak_rss_mib === "number"
    ) {
      const packaging =
        toolId === "graphify"
          ? "Python package (venv)"
          : toolId === "gitnexus"
            ? "Node.js CLI package"
            : "Standalone native binary";
      Object.assign(footprintCell, {
        status: "verified",
        summary: `${packaging}; ${Math.round(coldMetric.peak_rss_mib).toLocaleString("en-US")} MiB cold peak RSS on ${primaryCorpus}`,
        pinned_version: pinnedVersion,
        verified_date: runDate,
        source_type: "reproduced_run",
        source_ref: reportRef,
        manifest_ref: manifestRef,
      });
    }
  }

  return doc;
}

/**
 * Recursively finds an executable file matching `binaryName` under `dir`.
 * @param {string} dir
 * @param {string} binaryName
 * @returns {string | null}
 */
function findBinary(dir, binaryName) {
  const entries = fs.readdirSync(dir, { withFileTypes: true });
  for (const entry of entries) {
    const full = path.join(dir, entry.name);
    if (entry.isFile() && entry.name === binaryName) {
      return full;
    }
    if (entry.isDirectory()) {
      const found = findBinary(full, binaryName);
      if (found) return found;
    }
  }
  return null;
}

/**
 * Downloads a URL to `destPath` and verifies its SHA-256 digest.
 * @param {string} url
 * @param {string} destPath
 * @param {string} expectedSha256
 */
function downloadAndVerify(url, destPath, expectedSha256) {
  fs.mkdirSync(path.dirname(destPath), { recursive: true });
  if (!fs.existsSync(destPath) || sha256File(destPath) !== expectedSha256) {
    execFileSync("curl", ["--proto", "=https", "--tlsv1.2", "-fsSL", "-o", destPath, url], {
      stdio: "inherit",
    });
  }
  const actual = sha256File(destPath);
  if (actual !== expectedSha256) {
    fs.rmSync(destPath, { force: true });
    throw new Error(
      `SHA-256 mismatch for ${url}: expected ${expectedSha256}, got ${actual}`
    );
  }
}

/**
 * Installs all 5 pinned open-source local_graph peers into `peersDir` with
 * SHA-256 verification and returns a map of benchKey -> executable path.
 *
 * @param {string} peersDir
 * @returns {Record<string, string>}
 */
export function installPinnedPeers(peersDir) {
  fs.mkdirSync(peersDir, { recursive: true });
  const dlDir = path.join(peersDir, "downloads");
  const binDir = path.join(peersDir, "bin");
  fs.mkdirSync(dlDir, { recursive: true });
  fs.mkdirSync(binDir, { recursive: true });

  /** @type {Record<string, string>} */
  const installed = {};

  for (const [peerId, spec] of Object.entries(PINNED_PEERS)) {
    const filename = path.basename(new URL(spec.url).pathname);
    const archivePath = path.join(dlDir, filename);
    console.log(`[install] ${peerId} ${spec.version} -> verifying SHA-256...`);
    downloadAndVerify(spec.url, archivePath, spec.sha256);

    if (spec.installType === "tarball") {
      const extractDir = path.join(peersDir, "extract", peerId);
      let bin = fs.existsSync(extractDir) ? findBinary(extractDir, spec.binaryName) : null;
      if (!bin) {
        fs.rmSync(extractDir, { recursive: true, force: true });
        fs.mkdirSync(extractDir, { recursive: true });
        execFileSync("tar", ["-xzf", archivePath, "-C", extractDir], { stdio: "inherit" });
        bin = findBinary(extractDir, spec.binaryName);
      }
      if (!bin) {
        throw new Error(`Could not locate binary "${spec.binaryName}" after extracting ${archivePath}`);
      }
      fs.chmodSync(bin, 0o755);
      if (peerId === "gortex") {
        const wrapperPath = path.join(binDir, spec.binaryName);
        fs.writeFileSync(
          wrapperPath,
          [
            "#!/usr/bin/env bash",
            "set -euo pipefail",
            'if [[ "${1:-}" == "--version" ]]; then',
            `  "${bin}" version | head -n 1`,
            "  exit 0",
            "fi",
            'if [[ "${1:-}" == "call" && "${2:-}" == "reindex_repository" ]]; then',
            `  if ! "${bin}" status >/dev/null 2>&1; then`,
            `    "${bin}" daemon start --detach >/dev/null 2>&1 || true`,
            "    sleep 1",
            "  fi",
            `  "${bin}" track "$(pwd)" >/dev/null 2>&1 || true`,
            "fi",
            `exec "${bin}" "$@"`,
            "",
          ].join("\n"),
          { mode: 0o755 }
        );
        installed[spec.benchKey] = wrapperPath;
      } else {
        installed[spec.benchKey] = bin;
      }
    } else if (spec.installType === "pypi_wheel") {
      const venvDir = path.join(peersDir, "venvs", peerId);
      if (!fs.existsSync(path.join(venvDir, "bin", spec.binaryName))) {
        execFileSync("python3", ["-m", "venv", venvDir], { stdio: "inherit" });
        execFileSync(path.join(venvDir, "bin", "pip"), ["install", "--quiet", archivePath], {
          stdio: "inherit",
        });
      }
      const targetBin = path.join(venvDir, "bin", spec.binaryName);
      if (!fs.existsSync(targetBin)) {
        throw new Error(`Expected ${targetBin} after installing ${archivePath}`);
      }
      const wrapperPath = path.join(binDir, spec.binaryName);
      const venvPython = path.join(venvDir, "bin", "python3");
      fs.writeFileSync(
        wrapperPath,
        [
          "#!/usr/bin/env bash",
          'if [[ "${1:-}" == "--version" ]]; then',
          `  exec "${venvPython}" -c 'import importlib.metadata; print("graphify " + importlib.metadata.version("graphifyy"))'`,
          "fi",
          `exec "${targetBin}" "$@"`,
          "",
        ].join("\n"),
        { mode: 0o755 }
      );
      installed[spec.benchKey] = wrapperPath;
    } else if (spec.installType === "npm_tarball") {
      const pkgDir = path.join(peersDir, "npm", peerId);
      const binPath = path.join(pkgDir, "node_modules", ".bin", spec.binaryName);
      if (!fs.existsSync(binPath)) {
        fs.rmSync(pkgDir, { recursive: true, force: true });
        fs.mkdirSync(pkgDir, { recursive: true });
        execFileSync(
          "npm",
          ["install", "--prefix", pkgDir, "--no-audit", "--no-fund", archivePath],
          { stdio: "inherit" }
        );
      }
      if (!fs.existsSync(binPath)) {
        throw new Error(`Expected ${binPath} after installing ${archivePath}`);
      }
      const wrapperPath = path.join(binDir, spec.binaryName);
      fs.writeFileSync(
        wrapperPath,
        `#!/usr/bin/env bash\nexec "${binPath}" "$@"\n`,
        { mode: 0o755 }
      );
      installed[spec.benchKey] = wrapperPath;
    }
    console.log(`[install] ${peerId} -> ${installed[spec.benchKey]}`);
  }

  fs.writeFileSync(
    path.join(peersDir, "peers.json"),
    JSON.stringify(installed, null, 2) + "\n",
    "utf8"
  );
  return installed;
}

/**
 * Computes min / median / max for a non-empty numeric array.
 * @param {number[]} values
 */
function stats(values) {
  const sorted = values.slice().sort((a, b) => a - b);
  const mid = Math.floor(sorted.length / 2);
  const median =
    sorted.length % 2 === 1 ? sorted[mid] : (sorted[mid - 1] + sorted[mid]) / 2;
  return {
    n: sorted.length,
    min: sorted[0],
    median,
    max: sorted[sorted.length - 1],
  };
}

/**
 * Recursively computes total disk usage in bytes under `dirPath`.
 * @param {string} dirPath
 * @returns {number}
 */
function dirSizeBytes(dirPath) {
  if (!fs.existsSync(dirPath)) return 0;
  const st = fs.lstatSync(dirPath);
  if (st.isFile()) return st.size;
  if (!st.isDirectory()) return 0;
  let total = 0;
  for (const entry of fs.readdirSync(dirPath)) {
    total += dirSizeBytes(path.join(dirPath, entry));
  }
  return total;
}

/**
 * Measures cold-build peak RSS (MiB) of a CLI tool on a fresh temp copy of
 * `targetRepoPath` using POSIX `os.wait4` (ru_maxrss).
 * @param {string} toolKey
 * @param {string} binPath
 * @param {string} targetRepoPath
 * @returns {number | null}
 */
function measureColdPeakRssMib(toolKey, binPath, targetRepoPath) {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), `parity-rss-${toolKey}-`));
  try {
    const repoCopy = path.join(tmpDir, "repo");
    execFileSync("git", ["clone", "--quiet", "--no-hardlinks", targetRepoPath, repoCopy], {
      stdio: "ignore",
    });
    const env = { ...process.env };
    let argv = null;
    if (toolKey === "devmap") {
      const dbPath = path.join(tmpDir, "devmap.sqlite");
      argv = [binPath, "--db", dbPath, "--json", "--progress", "never", "build", repoCopy];
    } else if (toolKey === "codegraph") {
      argv = [binPath, "init", repoCopy, "--yes"];
    } else if (toolKey === "graphify") {
      env.GRAPHIFY_HOME = path.join(tmpDir, "graphify");
      argv = [binPath, "extract", repoCopy, "--code-only", "--no-cluster"];
    } else if (toolKey === "gitnexus") {
      env.GITNEXUS_HOME = path.join(tmpDir, "gitnexus-home");
      argv = [binPath, "analyze", repoCopy, "--index-only", "--name", "rss_probe"];
    } else {
      return null;
    }

    const pyProbe = [
      "import os, platform, subprocess, sys",
      "p = subprocess.Popen(sys.argv[1:], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)",
      "_, status, ru = os.wait4(p.pid, 0)",
      "rss_bytes = ru.ru_maxrss if platform.system() == 'Darwin' else ru.ru_maxrss * 1024",
      "print(f'{rss_bytes / (1024 * 1024):.1f}')",
      "sys.exit(os.waitstatus_to_exitcode(status))",
    ].join("; ");

    const res = spawnSync("python3", ["-c", pyProbe, ...argv], {
      cwd: repoCopy,
      env,
      encoding: "utf8",
      timeout: 180_000,
    });
    if (res.status !== 0) return null;
    const val = Number(res.stdout.trim());
    return Number.isFinite(val) && val > 0 ? val : null;
  } catch {
    return null;
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
}

/**
 * Runs interleaved `benchmarks/competition_bench.py --mode latency` sessions
 * (counterbalanced, A/A noise-floor calibrated, load-gated, with
 * `--cbm-persistence`) for DevMap and all 5 pinned local_graph peers into a
 * NEW dated directory, then normalizes into canonical v1 `summary.json` and
 * `REPORT.md`.
 */
export function runBenchmarkRefresh({
  repoRoot = REPO_ROOT,
  devmapBin,
  peerBins,
  outDir,
  repeat = 2,
  aaRounds = 2,
  maxLoad = 6.0,
  runDate,
  corpusDir = null,
  corpusName = "DevCouncil",
  singleSession = false,
}) {
  if (fs.existsSync(outDir)) {
    throw new Error(`Refusing to overwrite existing benchmark directory: ${outDir}`);
  }
  fs.mkdirSync(outDir, { recursive: true });

  const commit = execFileSync("git", ["rev-parse", "--short=8", "HEAD"], {
    cwd: repoRoot,
    encoding: "utf8",
  }).trim();

  // Determine corpus repository path and revision
  let targetRepoPath = repoRoot;
  let targetRev = execFileSync("git", ["rev-parse", "HEAD"], {
    cwd: repoRoot,
    encoding: "utf8",
  }).trim();
  let trackedFiles = execFileSync("git", ["ls-files"], {
    cwd: repoRoot,
    encoding: "utf8",
  })
    .trim()
    .split("\n")
    .filter(Boolean).length;

  if (corpusDir) {
    targetRepoPath = path.resolve(corpusDir);
    targetRev = execFileSync("git", ["rev-parse", "HEAD"], {
      cwd: targetRepoPath,
      encoding: "utf8",
    }).trim();
    trackedFiles = execFileSync("git", ["ls-files"], {
      cwd: targetRepoPath,
      encoding: "utf8",
    })
      .trim()
      .split("\n")
      .filter(Boolean).length;
  }

  const peerEntries = Object.entries(peerBins).filter(([, p]) => p && fs.existsSync(p));
  const sessions = singleSession
    ? [{ name: "all", peers: peerEntries }]
    : peerEntries.map(([k, v]) => ({ name: k, peers: [[k, v]] }));

  const safeCorpusSlug = corpusName.toLowerCase().replace(/[^a-z0-9_-]/g, "_").slice(0, 40);
  const allBinariesBefore = {};
  const allBinariesAfter = {};
  const allMeasurements = [];
  const allStoreSizes = {};
  const loadGateSummaries = [];

  for (const session of sessions) {
    const armCount = 1 + session.peers.length;
    const sessionRepeat = Math.max(repeat, armCount);
    const adjustedRepeat =
      sessionRepeat % armCount === 0
        ? sessionRepeat
        : sessionRepeat + (armCount - (sessionRepeat % armCount));

    const benchConfig = {
      devmap: path.resolve(devmapBin),
      cbm_persistence: true,
      repositories: [
        {
          name: safeCorpusSlug,
          path: targetRepoPath,
          revision: targetRev,
        },
      ],
    };
    for (const [benchKey, binPath] of session.peers) {
      benchConfig[benchKey] = path.resolve(binPath);
    }

    const scratchBase = fs.mkdtempSync(path.join(os.tmpdir(), `parity-${session.name}-`));
    const sessionDir = path.join(scratchBase, "run");
    const configPath = path.join(scratchBase, "cfg.json");
    fs.writeFileSync(configPath, JSON.stringify(benchConfig, null, 2) + "\n", "utf8");

    console.log(
      `[bench] Running competition_bench.py --mode latency (${session.name}, arms=${armCount}, repeat=${adjustedRepeat}, max-load=${maxLoad})...`
    );
    const benchRes = spawnSync(
      "python3",
      [
        path.join(repoRoot, "benchmarks", "competition_bench.py"),
        "--mode",
        "latency",
        "--config",
        configPath,
        "--out",
        sessionDir,
        "--repeat",
        String(adjustedRepeat),
        "--aa-rounds",
        String(aaRounds),
        "--max-load",
        String(maxLoad),
        "--cbm-persistence",
      ],
      {
        cwd: repoRoot,
        stdio: "inherit",
        timeout: 1_800_000,
      }
    );

    if (benchRes.status !== 0) {
      throw new Error(`competition_bench.py (${session.name}) exited with status ${benchRes.status}`);
    }

    const binBefore = JSON.parse(fs.readFileSync(path.join(sessionDir, "binaries.json"), "utf8"));
    const binAfter = JSON.parse(fs.readFileSync(path.join(sessionDir, "binaries-after.json"), "utf8"));
    const latSummary = JSON.parse(fs.readFileSync(path.join(sessionDir, "summary.json"), "utf8"));
    const meas = fs
      .readFileSync(path.join(sessionDir, "measurements.jsonl"), "utf8")
      .trim()
      .split("\n")
      .filter(Boolean)
      .map((line) => JSON.parse(line));

    Object.assign(allBinariesBefore, binBefore);
    Object.assign(allBinariesAfter, binAfter);
    allMeasurements.push(...meas);
    if (latSummary.store_sizes) {
      Object.assign(allStoreSizes, latSummary.store_sizes);
    }
    if (latSummary.load_gate) {
      loadGateSummaries.push(latSummary.load_gate);
    }

    // Measure on-disk store size before cleaning up cloned worktrees
    for (const toolKey of Object.keys(binBefore)) {
      const prefix = `${safeCorpusSlug}-${toolKey}`;
      if (allStoreSizes[prefix]?.total_bytes) continue;
      const stateDir = path.join(sessionDir, prefix);
      let bytes = 0;
      if (toolKey === "devmap") {
        bytes =
          dirSizeBytes(path.join(stateDir, "repo", ".devmap", "codeintel")) +
          dirSizeBytes(path.join(stateDir, "repo", ".devcouncil", "codeintel"));
      } else if (toolKey === "cbm") {
        bytes =
          dirSizeBytes(path.join(stateDir, "cbm")) +
          dirSizeBytes(path.join(stateDir, "repo", ".codebase-memory"));
      } else if (toolKey === "codegraph") {
        bytes = dirSizeBytes(path.join(stateDir, "repo", ".codegraph"));
      } else if (toolKey === "graphify") {
        bytes = dirSizeBytes(path.join(stateDir, "repo", "graphify-out"));
      } else if (toolKey === "gitnexus") {
        bytes =
          dirSizeBytes(path.join(stateDir, "gitnexus-home")) +
          dirSizeBytes(path.join(stateDir, "repo", ".gitnexus"));
      } else if (toolKey === "gortex") {
        bytes =
          dirSizeBytes(path.join(stateDir, "gortex")) +
          dirSizeBytes(path.join(stateDir, "repo", ".gortex")) +
          dirSizeBytes(path.join(os.homedir(), ".gortex", "cache"));
      }
      if (bytes > 0) {
        allStoreSizes[prefix] = { total_bytes: bytes };
      }
    }

    // Clean up temporary benchmark session directory
    fs.rmSync(scratchBase, { recursive: true, force: true });
  }

  // Stop gortex daemon if it was started during benchmarking
  const gortexBin = peerBins.gortex;
  if (gortexBin && fs.existsSync(gortexBin)) {
    spawnSync(gortexBin, ["daemon", "stop"], { stdio: "ignore", timeout: 10_000 });
  }

  // Verify no binary changed during run
  for (const key of Object.keys(allBinariesBefore)) {
    if (allBinariesBefore[key]?.sha256 !== allBinariesAfter[key]?.sha256) {
      throw new Error(`Binary "${key}" changed SHA-256 during benchmark run`);
    }
  }

  fs.writeFileSync(path.join(outDir, "binaries.json"), JSON.stringify(allBinariesBefore, null, 2) + "\n", "utf8");
  fs.writeFileSync(path.join(outDir, "binaries-after.json"), JSON.stringify(allBinariesAfter, null, 2) + "\n", "utf8");
  fs.writeFileSync(
    path.join(outDir, "measurements.jsonl"),
    allMeasurements.map((m) => JSON.stringify(m)).join("\n") + "\n",
    "utf8"
  );
  fs.writeFileSync(
    path.join(outDir, "provenance.json"),
    JSON.stringify(
      {
        run_date: runDate,
        host: `${os.type()} ${os.arch()} (${os.cpus().length} cores, ${Math.round(os.totalmem() / (1024 ** 3))} GB RAM)`,
        binaries_before: allBinariesBefore,
        binaries_after: allBinariesAfter,
      },
      null,
      2
    ) + "\n",
    "utf8"
  );

  const schemas = readSchemaVersions(repoRoot);
  const tools = {};
  const metrics = [];
  const accuracy = {};

  for (const [toolKey, binInfo] of Object.entries(allBinariesBefore)) {
    const toolId = BENCH_KEY_TO_TOOL_ID[toolKey] ?? toolKey;
    const peerSpec = PINNED_PEERS[toolId];
    const label =
      toolKey === "devmap"
        ? `DevMap ${normalizeVersion(binInfo.version)} (schema ${schemas.devmapStoreCurrent})`
        : peerSpec?.label ?? toolKey;
    const iface =
      toolKey === "cbm"
        ? "CLI (--persistence true)"
        : toolKey === "graphify"
          ? "CLI (AST-only, --no-cluster)"
          : toolKey === "gortex"
            ? "CLI/daemon"
            : "CLI";

    tools[toolKey] = {
      label,
      version: binInfo.version || (peerSpec ? peerSpec.version : "0.0.0"),
      sha256: binInfo.sha256 ?? "",
      interface: iface,
    };

    const prefix = `${safeCorpusSlug}-${toolKey}`;
    const toolRecords = allMeasurements.filter(
      (r) => typeof r.label === "string" && r.label.startsWith(`${prefix}-`) && !r.label.includes("-aa_")
    );
    const collectSec = (suffix) =>
      toolRecords
        .filter((r) => r.label === `${prefix}-${suffix}` && r.ok && typeof r.wall_ms === "number")
        .map((r) => r.wall_ms / 1000);
    const collectMs = (predicate) =>
      toolRecords
        .filter((r) => predicate(r.label) && r.ok && typeof r.wall_ms === "number")
        .map((r) => r.wall_ms);

    const coldVals = collectSec("cold");
    const editVals = collectSec("edit");
    const restoreVals = collectSec("restore");
    const searchVals = collectMs((l) => l === `${prefix}-check-edit` || l === `${prefix}-check-restore`);

    const storeBytes = allStoreSizes[prefix]?.total_bytes ?? 0;
    const storeMib = storeBytes > 0 ? Number((storeBytes / (1024 * 1024)).toFixed(1)) : null;
    const binPathForRss = toolKey === "devmap" ? devmapBin : peerBins[toolKey];
    const peakRssMib = binPathForRss ? measureColdPeakRssMib(toolKey, binPathForRss, targetRepoPath) : null;

    if (coldVals.length > 0) {
      metrics.push({
        corpus: corpusName,
        stage: "cold",
        tool: toolKey,
        unit: "s",
        ...stats(coldVals),
        peak_rss_mib: peakRssMib,
        store_mib: storeMib,
      });
    }
    if (restoreVals.length > 0) {
      metrics.push({
        corpus: corpusName,
        stage: "refresh",
        tool: toolKey,
        unit: "s",
        ...stats(restoreVals),
      });
    }
    if (editVals.length > 0) {
      metrics.push({
        corpus: corpusName,
        stage: "edit",
        tool: toolKey,
        unit: "s",
        ...stats(editVals),
      });
    }
    if (searchVals.length > 0) {
      metrics.push({
        corpus: corpusName,
        stage: "query_search",
        tool: toolKey,
        unit: "ms",
        ...stats(searchVals),
      });
    }

    const editVerified = toolRecords.filter((r) => r.label === `${prefix}-edit` && r.verified === true).length;
    const editTotal = toolRecords.filter((r) => r.label === `${prefix}-edit`).length;
    const restoreVerified = toolRecords.filter((r) => r.label === `${prefix}-restore` && r.verified === true).length;
    const restoreTotal = toolRecords.filter((r) => r.label === `${prefix}-restore`).length;

    accuracy[toolKey] = {
      defs_passed: editVerified + restoreVerified,
      defs_total: editTotal + restoreTotal,
      edit_passed: editVerified,
      edit_total: editTotal,
      languages: ["Rust", "Go", "TypeScript", "Python"],
    };
  }

  const allPassed = loadGateSummaries.every((g) => g.passed !== false);
  const observedLoads = allMeasurements
    .map((m) => (Array.isArray(m.loadavg) && typeof m.loadavg[0] === "number" ? m.loadavg[0] : null))
    .filter((v) => v !== null);
  const minLoad = observedLoads.length > 0 ? Math.min(...observedLoads) : null;
  const maxObservedLoad = observedLoads.length > 0 ? Math.max(...observedLoads) : null;
  const runId = path.basename(outDir);
  const manifest = buildCanonicalManifest({
    runId,
    runDate,
    title: `DevMap ${normalizeVersion(allBinariesBefore.devmap?.version ?? "0.2.5")} (schema ${schemas.devmapStoreCurrent}) vs pinned local_graph peers`,
    host: `${os.type()} ${os.arch()} (${os.cpus().length} cores, ${Math.round(os.totalmem() / (1024 ** 3))} GB RAM)`,
    repeatCount: repeat,
    interleaved: true,
    primaryStatistic: "min",
    rawPaths: ["summary.json", "provenance.json", "binaries.json", "binaries-after.json", "measurements.jsonl"],
    tools,
    corpora: [{ name: corpusName, commit, files: trackedFiles }],
    metrics,
    accuracy,
    loadGate: {
      max_load: maxLoad,
      passed: allPassed,
      min_load: minLoad,
      max_observed_load: maxObservedLoad,
      sessions: loadGateSummaries.length,
    },
  });

  fs.writeFileSync(path.join(outDir, "summary.json"), JSON.stringify(manifest, null, 2) + "\n", "utf8");
  fs.writeFileSync(path.join(outDir, "REPORT.md"), renderCompetitionReport(manifest), "utf8");
  return manifest;
}

/**
 * Applies a competition run directory to docs/parity/devmap.json and
 * regenerates docs/parity/devmap.md and docs/devmap/comparison.md.
 */
export function applyParityRefresh({
  repoRoot = REPO_ROOT,
  runDir,
  updatedDate,
  dryRun = false,
}) {
  const absRunDir = path.resolve(repoRoot, runDir);
  const runDirRel = path.relative(repoRoot, absRunDir).split(path.sep).join("/");
  const competitionManifest = JSON.parse(fs.readFileSync(path.join(absRunDir, "summary.json"), "utf8"));
  validateManifest(competitionManifest, runDirRel);

  const scipRunDirRel = "benchmarks/results/competition/20261218-scip-accuracy";
  const scipSummary = JSON.parse(
    fs.readFileSync(path.join(repoRoot, scipRunDirRel, "summary.json"), "utf8")
  );
  const accuracyRunDirRel = "benchmarks/results/accuracy/20261216-multirepo";
  const accuracySummary = JSON.parse(
    fs.readFileSync(path.join(repoRoot, accuracyRunDirRel, "summary.json"), "utf8")
  );

  const schemas = readSchemaVersions(repoRoot);
  const mcpToolCount = countMcpTools(repoRoot);
  const linkedGrammars = parseLinkedGrammarCount(
    fs.readFileSync(path.join(repoRoot, "rust", "fuzz", "README.md"), "utf8")
  );

  const dataPath = path.join(repoRoot, "docs", "parity", "devmap.json");
  const currentData = JSON.parse(fs.readFileSync(dataPath, "utf8"));
  const effectiveDate = updatedDate ?? competitionManifest.run_date;

  const updatedData = refreshParityMatrixData(currentData, {
    competitionManifest,
    competitionRunDirRel: runDirRel,
    scipSummary,
    scipRunDirRel,
    scipDate: "2026-12-18",
    accuracySummary,
    accuracyRunDirRel,
    accuracyDate: "2026-12-17",
    schemas,
    mcpToolCount,
    linkedGrammars,
    updatedDate: effectiveDate,
  });

  if (!dryRun) {
    fs.writeFileSync(dataPath, JSON.stringify(updatedData, null, 2) + "\n", "utf8");
    const genRes = runParityMatrix({
      dataPath,
      repoRoot,
      check: false,
      failOnStale: true,
    });
    if (!genRes.ok) {
      throw new Error(`Parity matrix validation failed after refresh:\n${genRes.errors.join("\n")}`);
    }
  }
  return updatedData;
}

function parseCliArgs(argv) {
  const opts = {
    installPeers: false,
    runBench: false,
    apply: false,
    dryRun: false,
    singleSession: false,
    peersDir: "/tmp/parity-peers",
    devmapBin: path.join(REPO_ROOT, "rust", "target", "release", "devmap"),
    runDir: null,
    outDir: null,
    corpusDir: null,
    corpusName: "DevCouncil",
    repeat: 2,
    aaRounds: 2,
    maxLoad: 6.0,
    date: new Date().toISOString().slice(0, 10),
  };

  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    if (arg === "--install-peers") opts.installPeers = true;
    else if (arg === "--run-bench") opts.runBench = true;
    else if (arg === "--apply") opts.apply = true;
    else if (arg === "--all") {
      opts.installPeers = true;
      opts.runBench = true;
      opts.apply = true;
    } else if (arg === "--dry-run") opts.dryRun = true;
    else if (arg === "--single-session") opts.singleSession = true;
    else if (arg === "--peers-dir") opts.peersDir = argv[++i];
    else if (arg === "--devmap") opts.devmapBin = argv[++i];
    else if (arg === "--run-dir") opts.runDir = argv[++i];
    else if (arg === "--out-dir") opts.outDir = argv[++i];
    else if (arg === "--corpus-dir") opts.corpusDir = argv[++i];
    else if (arg === "--corpus-name") opts.corpusName = argv[++i];
    else if (arg === "--repeat") opts.repeat = Number(argv[++i]);
    else if (arg === "--aa-rounds") opts.aaRounds = Number(argv[++i]);
    else if (arg === "--max-load") opts.maxLoad = Number(argv[++i]);
    else if (arg === "--date") opts.date = argv[++i];
    else {
      console.error(`Unknown argument: ${arg}`);
      process.exit(2);
    }
  }
  return opts;
}

function main() {
  const opts = parseCliArgs(process.argv.slice(2));
  if (!opts.installPeers && !opts.runBench && !opts.apply) {
    console.error(
      "Usage: node scripts/refresh-parity-matrix.mjs [--install-peers] [--run-bench] [--apply] [--all] [--peers-dir DIR] [--devmap BIN] [--out-dir DIR] [--run-dir DIR] [--corpus-dir DIR] [--corpus-name NAME] [--repeat N] [--aa-rounds N] [--max-load F] [--single-session] [--date YYYY-MM-DD] [--dry-run]"
    );
    process.exit(2);
  }

  let peerBins = {};
  if (opts.installPeers) {
    peerBins = installPinnedPeers(opts.peersDir);
  } else if (fs.existsSync(path.join(opts.peersDir, "peers.json"))) {
    peerBins = JSON.parse(fs.readFileSync(path.join(opts.peersDir, "peers.json"), "utf8"));
  }

  let runDir = opts.runDir;
  if (opts.runBench) {
    const compactDate = opts.date.replace(/-/g, "");
    const outDir =
      opts.outDir ??
      path.join(REPO_ROOT, "benchmarks", "results", "competition", `${compactDate}-parity-refresh`);
    runBenchmarkRefresh({
      repoRoot: REPO_ROOT,
      devmapBin: opts.devmapBin,
      peerBins,
      outDir,
      repeat: opts.repeat,
      aaRounds: opts.aaRounds,
      maxLoad: opts.maxLoad,
      runDate: opts.date,
      corpusDir: opts.corpusDir,
      corpusName: opts.corpusName,
      singleSession: opts.singleSession,
    });
    runDir = outDir;
  }

  if (opts.apply) {
    if (!runDir) {
      throw new Error("--apply requires --run-dir or --run-bench");
    }
    applyParityRefresh({
      repoRoot: REPO_ROOT,
      runDir,
      updatedDate: opts.date,
      dryRun: opts.dryRun,
    });
    console.log(
      opts.dryRun
        ? "Dry-run complete (no files written)."
        : "Updated docs/parity/devmap.json and regenerated docs/parity/devmap.md and docs/devmap/comparison.md."
    );
  }
}

if (process.argv[1] && path.resolve(process.argv[1]) === __filename) {
  main();
}
