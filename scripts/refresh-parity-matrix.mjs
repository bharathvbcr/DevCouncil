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
  lines.push("| Corpus | Tool | Cold Build | Undo of an Edit | 1-File Edit | Query Search | Store (MiB) | Peak RSS (MiB) |");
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
  // Cold builds, refreshes and edits run a different number of rounds, and
  // DevMap's rounds add up over every peer's session, so each names its own.
  const timed = (m, what) => `${m.min.toFixed(2)} s ${what} (min of ${m.n ?? repeatCount})`;
  if (cold) parts.push(timed(cold, "cold"));
  if (refresh) parts.push(timed(refresh, "undo of an edit"));
  if (edit) parts.push(timed(edit, "1-file edit"));
  if (parts.length === 0) return null;
  return `${parts.join(", ")} on ${corpusName}${extraNote ? ` (${extraNote})` : ""}`;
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
 * Writes raw artifacts, canonical v1 `summary.json`, and `REPORT.md` for a
 * single isolated `competition_bench.py --mode latency` session.
 * Never pools measurements across separate sessions.
 */
function writeSingleSessionArtifacts({
  repoRoot,
  sessionOutDir,
  runId,
  runDate,
  corpusName,
  safeCorpusSlug,
  commit,
  trackedFiles,
  targetRepoPath,
  devmapBin,
  peerBins,
  repeatCount,
  maxLoad,
  binariesBefore,
  binariesAfter,
  measurements,
  storeSizes,
  loadGateSummary,
}) {
  // Verify no binary changed during this session
  for (const key of Object.keys(binariesBefore)) {
    if (binariesBefore[key]?.sha256 !== binariesAfter[key]?.sha256) {
      throw new Error(`Binary "${key}" changed SHA-256 during benchmark run`);
    }
  }

  fs.mkdirSync(sessionOutDir, { recursive: true });
  fs.writeFileSync(path.join(sessionOutDir, "binaries.json"), JSON.stringify(binariesBefore, null, 2) + "\n", "utf8");
  fs.writeFileSync(path.join(sessionOutDir, "binaries-after.json"), JSON.stringify(binariesAfter, null, 2) + "\n", "utf8");
  fs.writeFileSync(
    path.join(sessionOutDir, "measurements.jsonl"),
    measurements.map((m) => JSON.stringify(m)).join("\n") + "\n",
    "utf8"
  );
  fs.writeFileSync(
    path.join(sessionOutDir, "provenance.json"),
    JSON.stringify(
      {
        run_date: runDate,
        host: `${os.type()} ${os.arch()} (${os.cpus().length} cores, ${Math.round(os.totalmem() / (1024 ** 3))} GB RAM)`,
        binaries_before: binariesBefore,
        binaries_after: binariesAfter,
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

  for (const [toolKey, binInfo] of Object.entries(binariesBefore)) {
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
    const toolRecords = measurements.filter(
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

    const storeBytes = storeSizes[prefix]?.total_bytes ?? 0;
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

  const passed = loadGateSummary ? loadGateSummary.passed !== false : true;
  const observedLoads = measurements
    .map((m) => (Array.isArray(m.loadavg) && typeof m.loadavg[0] === "number" ? m.loadavg[0] : null))
    .filter((v) => v !== null);
  const minLoad = observedLoads.length > 0 ? Math.min(...observedLoads) : null;
  const maxObservedLoad = observedLoads.length > 0 ? Math.max(...observedLoads) : null;
  const manifest = buildCanonicalManifest({
    runId,
    runDate,
    title: `DevMap ${normalizeVersion(binariesBefore.devmap?.version ?? "0.2.5")} (schema ${schemas.devmapStoreCurrent}) vs pinned local_graph peers`,
    host: `${os.type()} ${os.arch()} (${os.cpus().length} cores, ${Math.round(os.totalmem() / (1024 ** 3))} GB RAM)`,
    repeatCount,
    interleaved: true,
    primaryStatistic: "min",
    rawPaths: ["summary.json", "provenance.json", "binaries.json", "binaries-after.json", "measurements.jsonl"],
    tools,
    corpora: [{ name: corpusName, commit, files: trackedFiles }],
    metrics,
    accuracy,
    loadGate: {
      max_load: maxLoad,
      passed,
      min_load: minLoad,
      max_observed_load: maxObservedLoad,
      sessions: 1,
    },
  });

  validateManifest(manifest, runId, { strict: true });
  fs.writeFileSync(path.join(sessionOutDir, "summary.json"), JSON.stringify(manifest, null, 2) + "\n", "utf8");
  fs.writeFileSync(path.join(sessionOutDir, "REPORT.md"), renderCompetitionReport(manifest), "utf8");
  return manifest;
}

/**
 * Runs interleaved `benchmarks/competition_bench.py --mode latency` sessions
 * (counterbalanced, A/A noise-floor calibrated, load-gated, with
 * `--cbm-persistence`) for DevMap and all configured local_graph peers into a
 * NEW dated directory, then normalizes into canonical v1 `summary.json` and
 * `REPORT.md`.
 *
 * Defaults to `singleSession = true` so all tools share one counterbalanced
 * session under a single `session_id`. When `singleSession = false`, each
 * pairwise session is emitted into its own subdirectory with its own
 * `session_id` rather than pooling measurements across sessions.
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
  singleSession = true,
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
  if (!singleSession && peerEntries.length === 0) {
    throw new Error("No peer binaries available for isolated pairwise sessions");
  }
  const sessions = singleSession
    ? [{ name: "all", peers: peerEntries }]
    : peerEntries.map(([k, v]) => ({ name: k, peers: [[k, v]] }));

  const safeCorpusSlug = corpusName.toLowerCase().replace(/[^a-z0-9_-]/g, "_").slice(0, 40);
  const baseRunId = path.basename(outDir);
  /** @type {Array<{ name: string, manifest: Record<string, any>, outDir: string }>} */
  const sessionResults = [];

  for (const session of sessions) {
    const armCount = 1 + session.peers.length;
    const sessionRepeat = Math.max(2, repeat, armCount);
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
    const sessionStoreSizes = latSummary.store_sizes ? { ...latSummary.store_sizes } : {};

    // Measure on-disk store size before cleaning up cloned worktrees
    for (const toolKey of Object.keys(binBefore)) {
      const prefix = `${safeCorpusSlug}-${toolKey}`;
      if (sessionStoreSizes[prefix]?.total_bytes) continue;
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
        sessionStoreSizes[prefix] = { total_bytes: bytes };
      }
    }

    // Clean up temporary benchmark session directory
    fs.rmSync(scratchBase, { recursive: true, force: true });

    const sessionOutDir = singleSession ? outDir : path.join(outDir, session.name);
    const sessionRunId = singleSession ? baseRunId : `${baseRunId}-${session.name}`;
    const manifest = writeSingleSessionArtifacts({
      repoRoot,
      sessionOutDir,
      runId: sessionRunId,
      runDate,
      corpusName,
      safeCorpusSlug,
      commit,
      trackedFiles,
      targetRepoPath,
      devmapBin,
      peerBins,
      repeatCount: adjustedRepeat,
      maxLoad,
      binariesBefore: binBefore,
      binariesAfter: binAfter,
      measurements: meas,
      storeSizes: sessionStoreSizes,
      loadGateSummary: latSummary.load_gate,
    });
    sessionResults.push({ name: session.name, manifest, outDir: sessionOutDir });
  }

  // Stop gortex daemon if it was started during benchmarking
  const gortexBin = peerBins.gortex;
  if (gortexBin && fs.existsSync(gortexBin)) {
    spawnSync(gortexBin, ["daemon", "stop"], { stdio: "ignore", timeout: 10_000 });
  }

  if (singleSession) {
    return sessionResults[0].manifest;
  }

  const indexPayload = {
    isolated_sessions: true,
    sessions: sessionResults.map((s) => ({
      name: s.name,
      run_id: s.manifest.run_id,
      session_id: s.manifest.session_id,
      manifest_path: path.posix.join(s.name, "summary.json"),
    })),
  };
  fs.writeFileSync(path.join(outDir, "sessions.json"), JSON.stringify(indexPayload, null, 2) + "\n", "utf8");
  return {
    isolated_sessions: true,
    sessions: sessionResults.map((s) => s.manifest),
  };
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

export function parseCliArgs(argv) {
  const opts = {
    installPeers: false,
    runBench: false,
    apply: false,
    dryRun: false,
    singleSession: true,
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
    else if (arg === "--pairwise-sessions" || arg === "--no-single-session") opts.singleSession = false;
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
      "Usage: node scripts/refresh-parity-matrix.mjs [--install-peers] [--run-bench] [--apply] [--all] [--peers-dir DIR] [--devmap BIN] [--out-dir DIR] [--run-dir DIR] [--corpus-dir DIR] [--corpus-name NAME] [--repeat N] [--aa-rounds N] [--max-load F] [--single-session|--pairwise-sessions] [--date YYYY-MM-DD] [--dry-run]"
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
    if (opts.singleSession) {
      runDir = outDir;
    }
  }

  if (opts.apply) {
    if (!runDir) {
      throw new Error("--apply requires --run-dir or a single-session --run-bench run");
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
