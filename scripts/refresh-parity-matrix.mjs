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
import { countCoreMcpTools, countMcpTools, readSchemaVersions } from "./check-docs-drift.mjs";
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
    version: "1.6.7",
    tag: "v1.6.7",
    installType: "tarball",
    binaryName: "codegraph",
    url: "https://github.com/colbymchenry/codegraph/releases/download/v1.6.7/codegraph-linux-x64.tar.gz",
    sha256: "55910bef8053997c5ffd0224e87d6543a498f0ad7ac320458fb33df662217a16",
    sourceUrl: "https://github.com/colbymchenry/codegraph/releases/tag/v1.6.7",
  },
  "codebase-memory-mcp": {
    toolId: "codebase-memory-mcp",
    benchKey: "cbm",
    label: "codebase-memory-mcp",
    version: "0.13.0",
    tag: "v0.13.0",
    installType: "tarball",
    binaryName: "codebase-memory-mcp",
    url: "https://github.com/DeusData/codebase-memory-mcp/releases/download/v0.13.0/codebase-memory-mcp-linux-amd64-portable.tar.gz",
    sha256: "1d5faa15a19db9237fc5ccba5820f9c8c097b9e5001e28e99df7af98614c7681",
    sourceUrl: "https://github.com/DeusData/codebase-memory-mcp/releases/tag/v0.13.0",
  },
  graphify: {
    toolId: "graphify",
    benchKey: "graphify",
    label: "Graphify",
    version: "0.9.133",
    tag: "0.9.133",
    installType: "pypi_wheel",
    binaryName: "graphify",
    url: "https://files.pythonhosted.org/packages/cc/d5/85f65599d3631f459e1ebd9b933aa3d80eb585f8bea33f7e8c7360cd8998/graphifyy-0.9.133-py3-none-any.whl",
    sha256: "ad28346253898d79d75c36bd7a9ec8090482e5a01dc3683bcc3076f43a20b662",
    sourceUrl: "https://pypi.org/project/graphifyy/0.9.133/",
  },
  gitnexus: {
    toolId: "gitnexus",
    benchKey: "gitnexus",
    label: "GitNexus",
    version: "1.6.12",
    tag: "v1.6.12",
    installType: "npm_tarball",
    binaryName: "gitnexus",
    url: "https://registry.npmjs.org/gitnexus/-/gitnexus-1.6.12.tgz",
    sha256: "96391a6d66d448bf0978084951e9cee37e543b75e445cf9ad2cd1358d7d141e1",
    sourceUrl: "https://github.com/abhigyanpatwari/GitNexus/releases/tag/v1.6.12",
  },
  gortex: {
    toolId: "gortex",
    benchKey: "gortex",
    label: "Gortex",
    version: "0.64.14",
    tag: "v0.64.14",
    installType: "tarball",
    binaryName: "gortex",
    url: "https://github.com/zzet/gortex/releases/download/v0.64.14/gortex_linux_amd64.tar.gz",
    sha256: "b7afa946a6411108de6edcc61a614b93078d8aa1a891c6582d90a69b4e391ff9",
    sourceUrl: "https://github.com/zzet/gortex/releases/tag/v0.64.14",
  },
};

const LANGUAGE_LABELS = {
  rust: "Rust",
  go: "Go",
  typescript: "TypeScript",
  python: "Python",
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
  if (Array.isArray(opts.notes) && opts.notes.length > 0) {
    manifest.notes = opts.notes;
  }
  if (Array.isArray(opts.unverified) && opts.unverified.length > 0) {
    manifest.unverified = opts.unverified;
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
      const langs = Array.isArray(acc.languages) && acc.languages.length > 0 ? acc.languages.join(", ") : "—";
      lines.push(
        `| ${label} | ${acc.defs_passed ?? 0}/${acc.defs_total ?? 0} | ${acc.edit_passed ?? 0}/${acc.edit_total ?? 0} | ${langs} |`
      );
    }
  }

  if (Array.isArray(manifest.unverified)) {
    const failed = manifest.unverified.filter((u) => u && u.status === "unverified");
    if (failed.length > 0) {
      lines.push("", "## Unverified Cells", "");
      lines.push("| Corpus | Tool | Stage | Verified Reps | Reason |");
      lines.push("|---|---|---|---:|---|");
      for (const u of failed) {
        const reason = String(u.reason ?? "").replace(/\s+/g, " ").replace(/\|/g, "\\|").slice(0, 200);
        lines.push(`| ${u.corpus} | ${u.tool} | ${u.stage} | ${u.verified_reps}/${u.reps} | ${reason} |`);
      }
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
  // Cold builds, refreshes and edits run a different number of rounds, and
  // DevMap's rounds add up over every peer's session, so each names its own.
  const timed = (m, what) => {
    const secs = m.unit === "ms" ? m.min / 1000 : m.min;
    return `${secs.toFixed(2)} s ${what} (min of ${m.n ?? repeatCount})`;
  };
  if (cold) parts.push(timed(cold, "cold"));
  if (refresh) parts.push(timed(refresh, "unchanged refresh"));
  if (edit) parts.push(timed(edit, "1-file edit"));
  if (parts.length === 0) return null;
  return `${parts.join(", ")} on ${corpusName}${extraNote ? ` (${extraNote})` : ""}`;
}

/**
 * Formats a query latency summary sentence from canonical manifest metrics.
 */
function buildQuerySummary(metrics, corpusName, toolKey, extraNote = "") {
  const search = metrics.find((m) => m.corpus === corpusName && m.tool === toolKey && m.stage === "query_search");
  const callers = metrics.find(
    (m) =>
      m.corpus === corpusName &&
      m.tool === toolKey &&
      (m.stage === "query_callers" || m.stage === "callers")
  );
  const parts = [];
  if (search) parts.push(`${search.min.toFixed(1)}-${search.max.toFixed(1)} ms search (med ${search.median.toFixed(1)} ms)`);
  if (callers) parts.push(`${callers.min.toFixed(1)}-${callers.max.toFixed(1)} ms callers (med ${callers.median.toFixed(1)} ms)`);
  if (parts.length === 0) return null;
  const suffix = extraNote ? ` (${extraNote})` : "";
  return `${parts.join(", ")} on ${corpusName}${suffix}`;
}

const PARITY_REFRESH_REF = /-parity-refresh\/summary\.json$/;

/**
 * Whether a refresh may write this cell. A refresh is two ungated rounds, so
 * it fills a cell nobody has verified and renews its own earlier figures. A
 * figure from any other run or document stays, whatever its date: only a new
 * run of the same kind replaces it. The exception is a DevMap figure measured
 * on a store schema that is no longer the current one, because check-docs-drift
 * refuses it.
 *
 * @param {Record<string, any>} cell
 * @param {{ allChecksPassed: boolean, currentSchema?: number }} run
 */
function refreshMayWrite(cell, { allChecksPassed, currentSchema }) {
  if (cell.status !== "verified") return allChecksPassed;
  if (PARITY_REFRESH_REF.test(cell.manifest_ref ?? "")) return true;
  if (currentSchema === undefined || cell.source_type !== "reproduced_run") return false;
  const measuredOn = /\bschema (\d+)/.exec(cell.summary ?? "");
  return measuredOn !== null && Number(measuredOn[1]) !== currentSchema;
}

/**
 * Pure updater that refreshes docs/parity/devmap.json from a new competition
 * run manifest and the live MCP tool list. It writes only what the run
 * measured: build and query time, store size and peak memory. Languages,
 * caller accuracy and affected-test recall come from runs of their own.
 *
 * @param {Record<string, any>} currentData
 * @param {{
 *   competitionManifest: Record<string, any>,
 *   competitionRunDirRel: string,
 *   schemas: { devmapStoreCurrent: number, devmapStoreMinReader: number },
 *   mcpToolCount: number,
 *   mcpCoreToolCount: number,
 *   updatedDate: string,
 *   onKept?: (cell: Record<string, any>) => void,
 * }} inputs
 * @returns {Record<string, any>}
 */
export function refreshParityMatrixData(currentData, inputs) {
  const doc = structuredClone(currentData);
  const { competitionManifest, competitionRunDirRel, schemas, mcpToolCount, mcpCoreToolCount, updatedDate, onKept } = inputs;

  if (!isValidIsoDate(updatedDate)) {
    throw new Error(`Invalid updatedDate: ${updatedDate}`);
  }

  doc.updated_date = updatedDate;

  const findCell = (toolId, dimId) =>
    doc.cells.find((c) => c.tool_id === toolId && c.dimension_id === dimId);

  const primaryCorpus = competitionManifest.corpora?.[0]?.name ?? "DevCouncil";
  const primaryFiles = competitionManifest.corpora?.[0]?.files;
  const currentSchema = schemas.devmapStoreCurrent;

  const manifestRef = `${competitionRunDirRel}/summary.json`;

  // DevMap comes last, because its cells say whether the peers beside them
  // were measured in this run.
  const measuredTools = Object.entries(competitionManifest.tools)
    .map(([benchKey, toolInfo]) => ({ benchKey, toolInfo, toolId: BENCH_KEY_TO_TOOL_ID[benchKey] ?? benchKey }))
    .sort((a, b) => Number(a.toolId === "devmap") - Number(b.toolId === "devmap"));
  const peersMeasuredElsewhere = (dimensionId) =>
    doc.cells.some(
      (c) =>
        c.tool_id !== "devmap" &&
        c.dimension_id === dimensionId &&
        c.source_type === "reproduced_run" &&
        c.manifest_ref !== manifestRef
    );

  // The peers' own cells may keep figures from elsewhere, so a peer that beat
  // DevMap in this run is named in DevMap's cell.
  const aheadInRun = (stage, field, show) => {
    const measured = competitionManifest.metrics.filter(
      (m) => m.corpus === primaryCorpus && m.stage === stage && typeof m[field] === "number"
    );
    const own = measured.find((m) => m.tool === "devmap");
    if (!own) return [];
    return measured
      .filter((m) => m.tool !== "devmap" && m[field] < own[field])
      .sort((a, b) => a[field] - b[field])
      .map((m) => `${competitionManifest.tools[m.tool]?.label ?? m.tool} ${show(m[field])}`);
  };

  for (const { benchKey, toolInfo, toolId } of measuredTools) {
    const isDevmap = toolId === "devmap";
    const acc = competitionManifest.accuracy?.[benchKey] ?? competitionManifest.accuracy?.[toolId];
    const run = {
      allChecksPassed: Boolean(acc) && acc.defs_total > 0 && acc.defs_passed === acc.defs_total,
      currentSchema: isDevmap ? currentSchema : undefined,
    };

    const write = (dimensionId, summary, ahead = []) => {
      const cell = findCell(toolId, dimensionId);
      if (!cell || !summary) return;
      if (!refreshMayWrite(cell, run)) {
        onKept?.(cell);
        return;
      }
      const notes = [];
      if (isDevmap && ahead.length > 0) notes.push(`ahead of DevMap in this run: ${ahead.join(", ")}`);
      if (isDevmap && peersMeasuredElsewhere(dimensionId)) {
        notes.push("peer figures in this row are from other runs");
      }
      Object.assign(cell, {
        status: "verified",
        summary: [summary, ...notes].join("; "),
        pinned_version: normalizeVersion(toolInfo.version),
        verified_date: competitionManifest.run_date,
        source_type: "reproduced_run",
        source_ref: `${competitionRunDirRel}/REPORT.md`,
        manifest_ref: manifestRef,
      });
      delete cell.verification_path;
      delete cell.blocker_reason;
    };

    const filesNote = primaryFiles ? `, ${primaryFiles.toLocaleString("en-US")} files` : "";
    write(
      "index_build_incremental_time",
      buildTimingSummary(
        competitionManifest.metrics,
        primaryCorpus,
        benchKey,
        competitionManifest.repeat_count,
        isDevmap ? `schema ${currentSchema}${filesNote}` : toolInfo.interface ?? ""
      ),
      [
        ...aheadInRun("cold", "min", (v) => `${v.toFixed(2)} s cold`),
        ...aheadInRun("edit", "min", (v) => `${v.toFixed(2)} s 1-file edit`),
      ]
    );
    write(
      "query_latency",
      buildQuerySummary(
        competitionManifest.metrics,
        primaryCorpus,
        benchKey,
        isDevmap ? `schema ${currentSchema}, CLI` : toolInfo.interface ?? "CLI"
      ),
      aheadInRun("query_search", "median", (v) => `${v.toFixed(1)} ms search median`)
    );

    const cold = competitionManifest.metrics.find(
      (m) => m.corpus === primaryCorpus && m.tool === benchKey && m.stage === "cold"
    );
    if (typeof cold?.store_mib === "number") {
      const size =
        cold.store_mib > 0 && cold.store_mib < 1 ? cold.store_mib.toFixed(1) : `${Math.round(cold.store_mib)}`;
      write(
        "store_size",
        isDevmap
          ? `${size} MiB SQLite store on ${primaryCorpus} (schema ${currentSchema})`
          : `${size} MiB on ${primaryCorpus}`,
        aheadInRun("cold", "store_mib", (v) => `${Math.round(v)} MiB`)
      );
    }
    if (typeof cold?.peak_rss_mib === "number") {
      const packaging = isDevmap
        ? "Single native devmap binary"
        : toolId === "graphify"
          ? "Python package (venv)"
          : toolId === "gitnexus"
            ? "Node.js CLI package"
            : "Standalone native binary";
      const rss = Math.round(cold.peak_rss_mib).toLocaleString("en-US");
      write(
        "install_footprint",
        `${packaging}; ${rss} MiB cold peak RSS on ${primaryCorpus}${isDevmap ? ` (schema ${currentSchema})` : ""}`,
        aheadInRun("cold", "peak_rss_mib", (v) => `${Math.round(v).toLocaleString("en-US")} MiB`)
      );
    }
  }

  // Both counts are read from the server's own list, not from the run. A reader who
  // sees only the total expects to be served all of them.
  const devmapMcp = findCell("devmap", "mcp_tool_coverage");
  if (devmapMcp) {
    const devmapTool = competitionManifest.tools.devmap;
    Object.assign(devmapMcp, {
      status: "verified",
      summary:
        `${mcpToolCount} native MCP tools in the read-only catalog, ${mcpCoreToolCount} of them in the core set; ` +
        `\`devmap mcp\` serves the core set by default and all ${mcpToolCount} with \`--tools all\``,
      verified_date: updatedDate,
      source_type: "public_doc",
      source_ref: "docs/cli-reference.md",
    });
    if (devmapTool) devmapMcp.pinned_version = normalizeVersion(devmapTool.version);
    delete devmapMcp.manifest_ref;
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
      installed[spec.benchKey] = bin;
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
 * Returns the canonical interface description for a benchmark tool key.
 * @param {string} toolKey
 * @returns {string}
 */
function toolInterface(toolKey) {
  if (toolKey === "cbm" || toolKey === "gortex") return "CLI + MCP, resident daemon";
  if (toolKey === "graphify") return "CLI + MCP (--code-only --no-cluster)";
  return "CLI + MCP";
}

/**
 * Probes a corpus repository to select a language, probe file, query file,
 * query symbol, and optional callers/warmup symbol for `benchmarks/peer_stages.py`.
 * @param {string} targetRepoPath
 * @param {string[]} trackedFiles
 * @returns {{
 *   language: "rust" | "python" | "go" | "typescript",
 *   probe_file: string,
 *   query_file: string,
 *   query_symbol: string,
 *   query_callers?: Array<[string, string]>,
 *   warmup_symbol?: string,
 * }}
 */
export function detectCorpusProbe(targetRepoPath, trackedFiles) {
  const fileSet = new Set(trackedFiles);
  const dcLib = "rust/dc-compat/src/lib.rs";
  const dcMain = "rust/dc-compat/src/main.rs";
  if (fileSet.has(dcLib) && fileSet.has(dcMain)) {
    const libSrc = fs.readFileSync(path.join(targetRepoPath, dcLib), "utf8");
    const mainSrc = fs.readFileSync(path.join(targetRepoPath, dcMain), "utf8");
    if (/\bpub\s+fn\s+manifest_digest\s*\(/.test(libSrc) && /\bmanifest_digest\s*\(/.test(mainSrc)) {
      return {
        language: "rust",
        probe_file: dcMain,
        query_file: dcLib,
        query_symbol: "manifest_digest",
        query_callers: [[dcMain, "run"]],
        warmup_symbol: "run_check",
      };
    }
  }

  const detectors = [
    {
      language: /** @type {const} */ ("rust"),
      ext: ".rs",
      skip: (f) => f.includes("/tests/") || f.endsWith("_test.rs"),
      defRe: /^\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?fn\s+([a-zA-Z_][a-zA-Z0-9_]*)\s*[<(]/m,
    },
    {
      language: /** @type {const} */ ("python"),
      ext: ".py",
      skip: (f) => path.basename(f).startsWith("test_"),
      defRe: /^def\s+([a-zA-Z_][a-zA-Z0-9_]*)\s*\(/m,
    },
    {
      language: /** @type {const} */ ("go"),
      ext: ".go",
      skip: (f) => f.endsWith("_test.go"),
      defRe: /^func\s+([a-zA-Z_][a-zA-Z0-9_]*)\s*[(\[]/m,
    },
    {
      language: /** @type {const} */ ("typescript"),
      ext: ".ts",
      skip: (f) => f.endsWith(".d.ts") || f.endsWith(".test.ts") || f.endsWith(".spec.ts"),
      defRe: /^\s*export\s+(?:async\s+)?function\s+([a-zA-Z_][a-zA-Z0-9_]*)\s*[<(]/m,
    },
  ];

  for (const det of detectors) {
    const candidates = trackedFiles.filter((f) => f.endsWith(det.ext) && !det.skip(f));
    for (const rel of candidates) {
      const src = fs.readFileSync(path.join(targetRepoPath, rel), "utf8");
      const m = det.defRe.exec(src);
      if (m && m[1] !== "main") {
        return {
          language: det.language,
          probe_file: rel,
          query_file: rel,
          query_symbol: m[1],
          query_callers: [],
        };
      }
    }
  }

  throw new Error(`Could not detect a supported Rust/Python/Go/TypeScript probe file in ${targetRepoPath}`);
}

/**
 * Builds the JSON configuration expected by `benchmarks/peer_stages.py`.
 * @param {{
 *   devmapBin: string,
 *   devmapVersion: string,
 *   devmapStoreSchema: number,
 *   peerBins: Record<string, string>,
 *   corpusName: string,
 *   targetRepoPath: string,
 *   targetRev: string,
 *   trackedFiles: number,
 *   corpusProbe: {
 *     language: string,
 *     probe_file: string,
 *     query_file: string,
 *     query_symbol: string,
 *     query_callers?: Array<[string, string]>,
 *     warmup_symbol?: string,
 *   },
 *   title?: string,
 *   notes?: string[],
 * }} opts
 */
export function buildPeerStagesConfig(opts) {
  const devmapShortVer = normalizeVersion(opts.devmapVersion || "0.2.5");
  const tools = {
    devmap: {
      binary: path.resolve(opts.devmapBin),
      label: `DevMap ${devmapShortVer} (schema ${opts.devmapStoreSchema})`,
      version: opts.devmapVersion || devmapShortVer,
      interface: toolInterface("devmap"),
    },
  };

  for (const [benchKey, binPath] of Object.entries(opts.peerBins ?? {})) {
    if (!binPath) continue;
    const toolId = BENCH_KEY_TO_TOOL_ID[benchKey] ?? benchKey;
    const peerSpec = PINNED_PEERS[toolId];
    tools[benchKey] = {
      binary: path.resolve(binPath),
      label: peerSpec?.label ?? benchKey,
      version: peerSpec?.version ?? "0.0.0",
      interface: toolInterface(benchKey),
    };
  }

  const repoEntry = {
    name: opts.corpusName,
    path: path.resolve(opts.targetRepoPath),
    revision: opts.targetRev,
    language: opts.corpusProbe.language,
    files: opts.trackedFiles,
    probe_file: opts.corpusProbe.probe_file,
    query_file: opts.corpusProbe.query_file,
    query_symbol: opts.corpusProbe.query_symbol,
  };
  if (Array.isArray(opts.corpusProbe.query_callers) && opts.corpusProbe.query_callers.length > 0) {
    repoEntry.query_callers = opts.corpusProbe.query_callers;
  }
  if (opts.corpusProbe.warmup_symbol) {
    repoEntry.warmup_symbol = opts.corpusProbe.warmup_symbol;
  }

  return {
    title:
      opts.title ??
      `DevMap ${devmapShortVer} (schema ${opts.devmapStoreSchema}) vs pinned local_graph peers`,
    notes: opts.notes ?? [
      "Executed via benchmarks/peer_stages.py with isolated per-run XDG/runtime state and TreeRss peak memory capture.",
    ],
    tools,
    repositories: [repoEntry],
  };
}

/**
 * Normalizes `benchmarks/peer_stages.py` outputs into a canonical v1 competition
 * manifest suitable for `validateManifest()`, `renderCompetitionReport()`, and
 * `applyParityRefresh()`.
 *
 * @param {{
 *   runId: string,
 *   runDate: string,
 *   peerSummary: Record<string, any>,
 *   samples: Array<Record<string, any>>,
 *   provenance?: Record<string, any>,
 *   unverified?: Array<Record<string, any>>,
 *   corpusLanguages: Record<string, string>,
 *   rawPaths?: string[],
 * }} opts
 */
export function normalizePeerStagesRun(opts) {
  const { runId, runDate, peerSummary, samples, provenance, unverified, corpusLanguages } = opts;

  /** @type {Record<string, any>} */
  const tools = {};
  for (const [toolKey, info] of Object.entries(peerSummary.tools ?? {})) {
    const binIdentity = provenance?.binaries?.[toolKey]?.["*"];
    tools[toolKey] = {
      label: info.label,
      version: binIdentity?.version || info.version,
      sha256: info.sha256 || binIdentity?.sha256 || "",
      interface: info.interface ?? toolInterface(toolKey),
    };
  }

  const metrics = (peerSummary.metrics ?? [])
    .filter((m) => m.stage !== "restore")
    .map((m) => {
      if (m.stage === "edit" && m.unit === "ms") {
        return {
          ...m,
          unit: "s",
          min: Number((m.min / 1000).toFixed(4)),
          median: Number((m.median / 1000).toFixed(4)),
          max: Number((m.max / 1000).toFixed(4)),
        };
      }
      return { ...m };
    });

  /** @type {Record<string, any>} */
  const accuracy = {};
  for (const toolKey of Object.keys(tools)) {
    const toolSamples = samples.filter((s) => s.tool === toolKey);
    const defSamples = toolSamples.filter((s) => s.stage === "query_search" && !s.not_applicable);
    const editSamples = toolSamples.filter((s) => s.stage === "edit" && !s.not_applicable);
    const defsPassed = defSamples.filter((s) => s.verified === true).length;
    const editPassed = editSamples.filter((s) => s.verified === true).length;

    const verifiedLangSet = new Set();
    for (const s of [...defSamples, ...editSamples]) {
      if (s.verified !== true) continue;
      const rawLang = corpusLanguages[s.repo];
      if (!rawLang) continue;
      const label = LANGUAGE_LABELS[rawLang.toLowerCase()] ?? rawLang;
      verifiedLangSet.add(label);
    }

    accuracy[toolKey] = {
      defs_passed: defsPassed,
      defs_total: defSamples.length,
      edit_passed: editPassed,
      edit_total: editSamples.length,
      languages: [...verifiedLangSet],
    };
  }

  return buildCanonicalManifest({
    runId,
    runDate,
    title: peerSummary.title,
    host: peerSummary.host,
    repeatCount: peerSummary.repeat_count,
    interleaved: peerSummary.interleaved ?? true,
    primaryStatistic: peerSummary.primary_statistic ?? "min",
    rawPaths: opts.rawPaths ?? ["summary.json", "provenance.json", "samples.json", "unverified.json"],
    tools,
    corpora: peerSummary.corpora,
    metrics,
    accuracy,
    notes: peerSummary.notes,
    unverified,
  });
}

/**
 * Runs interleaved `benchmarks/peer_stages.py` cycles (with isolated per-run
 * XDG/runtime state, daemon lifecycle outside timings, TreeRss peak memory
 * capture for all peers, and unchanged `refresh` distinct from `restore`) into
 * a NEW dated directory, then normalizes into canonical v1 `summary.json` and
 * `REPORT.md`.
 */
export function runBenchmarkRefresh({
  repoRoot = REPO_ROOT,
  devmapBin,
  peerBins,
  outDir,
  repeat = 2,
  maxLoad = 6.0,
  maxBusy = null,
  timeout = 600,
  runDate,
  corpusDir = null,
  corpusName = "DevCouncil",
}) {
  if (fs.existsSync(outDir)) {
    throw new Error(`Refusing to overwrite existing benchmark directory: ${outDir}`);
  }
  fs.mkdirSync(outDir, { recursive: true });

  const targetRepoPath = corpusDir ? path.resolve(corpusDir) : repoRoot;
  const targetRev = execFileSync("git", ["rev-parse", "HEAD"], {
    cwd: targetRepoPath,
    encoding: "utf8",
  }).trim();
  const trackedFileList = execFileSync("git", ["ls-files"], {
    cwd: targetRepoPath,
    encoding: "utf8",
  })
    .trim()
    .split("\n")
    .filter(Boolean);

  const corpusProbe = detectCorpusProbe(targetRepoPath, trackedFileList);
  const schemas = readSchemaVersions(repoRoot);

  let devmapVersion = "0.2.5";
  try {
    devmapVersion = execFileSync(devmapBin, ["--version"], { encoding: "utf8" }).trim().split("\n")[0];
  } catch {
    // peer_stages.py binary_identity() will probe and validate the binary directly
  }

  const availablePeers = Object.fromEntries(
    Object.entries(peerBins ?? {}).filter(([, p]) => p && fs.existsSync(p))
  );

  const peerStagesConfig = buildPeerStagesConfig({
    devmapBin,
    devmapVersion,
    devmapStoreSchema: schemas.devmapStoreCurrent,
    peerBins: availablePeers,
    corpusName,
    targetRepoPath,
    targetRev,
    trackedFiles: trackedFileList.length,
    corpusProbe,
  });

  const runId = path.basename(outDir);
  const effectiveMaxBusy =
    typeof maxBusy === "number" && Number.isFinite(maxBusy)
      ? maxBusy
      : Math.min(1.0, Math.max(0.1, maxLoad / Math.max(1, os.cpus().length)));

  // Keep scratch path short so Unix domain sockets inside isolated state dirs stay under sun_path limits.
  const scratchBase = fs.mkdtempSync(path.join(os.tmpdir(), "ps-"));
  const configPath = path.join(scratchBase, "cfg.json");
  const stageOutDir = path.join(scratchBase, "out");
  fs.writeFileSync(configPath, JSON.stringify(peerStagesConfig, null, 2) + "\n", "utf8");

  try {
    console.log(
      `[bench] Running benchmarks/peer_stages.py (tools=${Object.keys(peerStagesConfig.tools).length}, reps=${repeat}, max-busy=${effectiveMaxBusy.toFixed(2)})...`
    );
    const benchRes = spawnSync(
      "python3",
      [
        path.join(repoRoot, "benchmarks", "peer_stages.py"),
        "--config",
        configPath,
        "--out",
        stageOutDir,
        "--reps",
        String(repeat),
        "--timeout",
        String(timeout),
        "--max-busy",
        String(effectiveMaxBusy),
        "--run-id",
        runId,
      ],
      {
        cwd: repoRoot,
        stdio: "inherit",
        timeout: 3_600_000,
      }
    );

    if (benchRes.status !== 0) {
      throw new Error(`benchmarks/peer_stages.py exited with status ${benchRes.status}`);
    }

    const peerSummary = JSON.parse(fs.readFileSync(path.join(stageOutDir, "summary.json"), "utf8"));
    const samples = JSON.parse(fs.readFileSync(path.join(stageOutDir, "samples.json"), "utf8"));
    const provenance = JSON.parse(fs.readFileSync(path.join(stageOutDir, "provenance.json"), "utf8"));
    const unverified = JSON.parse(fs.readFileSync(path.join(stageOutDir, "unverified.json"), "utf8"));

    for (const rawFile of ["provenance.json", "samples.json", "unverified.json"]) {
      fs.copyFileSync(path.join(stageOutDir, rawFile), path.join(outDir, rawFile));
    }

    const corpusLanguages = Object.fromEntries(
      peerStagesConfig.repositories.map((r) => [r.name, r.language])
    );

    const manifest = normalizePeerStagesRun({
      runId,
      runDate,
      peerSummary,
      samples,
      provenance,
      unverified,
      corpusLanguages,
    });

    fs.writeFileSync(path.join(outDir, "summary.json"), JSON.stringify(manifest, null, 2) + "\n", "utf8");
    fs.writeFileSync(path.join(outDir, "REPORT.md"), renderCompetitionReport(manifest), "utf8");
    return manifest;
  } finally {
    fs.rmSync(scratchBase, { recursive: true, force: true });
  }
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

  const schemas = readSchemaVersions(repoRoot);
  const mcpToolCount = countMcpTools(repoRoot);
  const mcpCoreToolCount = countCoreMcpTools(repoRoot);

  const dataPath = path.join(repoRoot, "docs", "parity", "devmap.json");
  const currentData = JSON.parse(fs.readFileSync(dataPath, "utf8"));
  const effectiveDate = updatedDate ?? competitionManifest.run_date;

  /** @type {Record<string, any>[]} */
  const kept = [];
  const updatedData = refreshParityMatrixData(currentData, {
    competitionManifest,
    competitionRunDirRel: runDirRel,
    schemas,
    mcpToolCount,
    mcpCoreToolCount,
    updatedDate: effectiveDate,
    onKept: (cell) => kept.push(cell),
  });
  for (const cell of kept) {
    const reason = cell.status === "verified" ? cell.manifest_ref ?? cell.source_ref : "a check of this tool failed in the run";
    console.log(`[apply] kept ${cell.tool_id} ${cell.dimension_id}: ${reason}`);
  }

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
