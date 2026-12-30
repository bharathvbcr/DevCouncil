#!/usr/bin/env node
/**
 * Generate marker-delimited benchmark documentation blocks in DevCouncil from
 * committed competition run artifacts (summary.json, provenance.json,
 * comparison.json, semantics-audit.json).
 *
 * Modes:
 *   node scripts/gen-benchmark-docs.mjs          # regenerate all managed blocks
 *   node scripts/gen-benchmark-docs.mjs --check  # exit 1 with diff if any block drifted
 *
 * Zero third-party dependencies (Node.js built-ins only).
 */

import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
export const REPO_ROOT = path.resolve(__dirname, "..");
export const COMPETITION_DIR = path.join(REPO_ROOT, "benchmarks", "results", "competition");

const VALID_UNITS = new Set(["s", "ms", "B_instr"]);
const VALID_PRIMARY_STATS = new Set(["min", "median"]);
const VALID_CORPUS_TIERS = new Set(["small", "large"]);
const DATE_RE = /^\d{4}-\d{2}-\d{2}$/;

export const PRE_GATE_V022_DISCLAIMER =
  "> **Pre-gate historical baseline:** Recorded before A/A noise-floor calibration and SCIP-verified caller accuracy gates; treat as descriptive historical context rather than a noise-gated verdict.";

export const DEFAULT_MAX_RUN_AGE_DAYS = 90;
export const ACTIVE_SUMMARY_BLOCKS = new Set([
  "benchmark-summary",
  "devmap-comparison-summary",
  "devmap-readme-benchmarks",
]);
const GENERATED_BEGIN_RE = /^\s*<!--\s*BEGIN GENERATED:\s*([^>\s]+)\s*-->/;
const GENERATED_END_RE = /<!--\s*END GENERATED:\s*[^>]+-->/;
const FENCE_OPEN_RE = /^\s*(`{3,}|~{3,})/;
const TABLE_SEPARATOR_RE = /^\|?\s*:?-{3,}:?\s*(\|\s*:?-{3,}:?\s*)+\|?$/;
const COMPETITOR_HEADER_RE =
  /\b(codegraph|gitnexus|graphify|gortex|codebase-memory-mcp|cbm|orbit|ripgrep|competitor|comparator|other\s+tools)\b/i;
const DEVMAP_OR_DIM_HEADER_RE =
  /^\*{0,2}\s*(?:devmap(?:\s+[\d.]+)?|devcouncil|dimension|feature|category|metric|tool|stage|repo|symbol|arm\s+comparison|scenario|command|question|scope|module|topic|kind|the\s+guide\s+file)\s*\*{0,2}$/i;
const PUBLIC_URL_RE = /https?:\/\/\S+/i;
const INLINE_DATE_RE = /\b\d{4}-\d{2}-\d{2}\b/;
const UNVERIFIED_MARKER_RE = /\bunverified\b/i;
const MARKDOWN_LINK_RE = /\[[^\]]*\]\(([^)\s]+)\)/g;
const MANIFEST_OR_REPORT_PATH_RE = /(?:^|\/)(?:summary\.json|REPORT\.md)$/;
const COMPETITION_RUN_LINK_RE = /(?:^|\/)benchmarks\/results\/competition\/([^/\s)]+)\//;
const ACCURACY_RUN_LINK_RE = /(?:^|\/)benchmarks\/results\/accuracy\/([^/\s)]+)\//;
const SUSPECTS_PASSED_RE =
  /\b(?:regression\s+suspects|devmap\s+suspects)\b[^.\n]{0,80}\bpassed\b|\bpassed\s+vs\s+`?git\s+blame`?\s+recency\b/i;
const ZERO_ALLOC_CLAIM_RE =
  /\b(?:zero[- ]alloc(?:ation)?|0[- ]alloc(?:ation)?|0\s+bytes?\s+(?:on\s+idle|per\s+tick|alloc|allocated|overhead))\b/i;
const SPEEDUP_CLAIM_RE =
  /\b\d+(?:\.\d+)?\s*(?:[x×]\s*(?:faster|slower|(?:[a-z]+\s+)?speedup|quicker|smaller|larger|lower\s+latency|less\s+memory|less\s+overhead)|%\s*(?:faster|slower|smaller|larger|speedup|lower\s+latency|less\s+memory|less\s+overhead|latency\s+reduction|memory\s+reduction))\b/i;
const PERF_UNIT_RE =
  /(?:sub-?\s*)?\b\d+(?:\.\d+)?\s*(?:ns|us|µs|ms|sec|seconds|s(?=\s+(?:startup|latency|prefill|cold|warm|refresh|edit|edited|queries|query|dispatch|ttft|to\s+query-ready))|tok\/s|tokens\/s|ops\/s|req\/s|mb\/s|gb\/s|fps)\b/i;
const PERF_CONTEXT_RE =
  /\b(?:startup|latency|prefill|dispatch|overhead|throughput|benchmark|faster|slower|speedup|p50|p95|p99|cold(?:\s+start|\s+index)?|warm(?:\s+start)?|unchanged\s+refresh|edited|queries|query|idle\s+tick|render(?:ing)?|frame\s+time|alloc(?:ation)?s?|memory\s+footprint|ttft|median|regression)\b/i;

function ageInDaysUtc(fromIsoDate, toIsoDate) {
  if (!DATE_RE.test(fromIsoDate) || !DATE_RE.test(toIsoDate)) return null;
  const [fy, fm, fd] = fromIsoDate.split("-").map(Number);
  const [ty, tm, td] = toIsoDate.split("-").map(Number);
  const fromMs = Date.UTC(fy, fm - 1, fd);
  const toMs = Date.UTC(ty, tm - 1, td);
  return Math.floor((toMs - fromMs) / 86_400_000);
}

function isPreGateCompetitionRun(runId, runDate) {
  if (/^202609\d{2}-/.test(runId)) return true;
  if (typeof runDate === "string" && DATE_RE.test(runDate) && runDate < "2026-10-01") return true;
  return false;
}

function resolveCompetitionRunDate(repoRoot, runId) {
  const summaryPath = path.join(repoRoot, "benchmarks", "results", "competition", runId, "summary.json");
  if (fs.existsSync(summaryPath)) {
    try {
      const raw = JSON.parse(fs.readFileSync(summaryPath, "utf8"));
      if (raw && typeof raw.run_date === "string" && DATE_RE.test(raw.run_date)) {
        return raw.run_date;
      }
    } catch {
      // fall through to run_id prefix
    }
  }
  const derived = deriveRunDateFromId(runId);
  return derived !== "0000-00-00" ? derived : null;
}

export function discoverAccuracyRuns(repoRoot = REPO_ROOT) {
  const accuracyDir = path.join(repoRoot, "benchmarks", "results", "accuracy");
  if (!fs.existsSync(accuracyDir)) return [];
  const entries = fs.readdirSync(accuracyDir, { withFileTypes: true });
  const runs = [];
  for (const entry of entries) {
    if (!entry.isDirectory()) continue;
    const runId = entry.name;
    const runDate = deriveRunDateFromId(runId);
    if (runDate === "0000-00-00") continue;
    const dir = path.join(accuracyDir, runId);
    const summaryPath = path.join(dir, "summary.json");
    const reportPath = path.join(dir, "REPORT.md");
    if (!fs.existsSync(summaryPath) && !fs.existsSync(reportPath)) continue;
    let verdicts = null;
    if (fs.existsSync(summaryPath)) {
      try {
        const raw = JSON.parse(fs.readFileSync(summaryPath, "utf8"));
        if (raw && typeof raw.verdicts === "object") {
          verdicts = raw.verdicts;
        }
      } catch {
        verdicts = null;
      }
    }
    runs.push({ run_id: runId, run_date: runDate, verdicts });
  }
  runs.sort((a, b) => {
    if (a.run_date !== b.run_date) return b.run_date.localeCompare(a.run_date);
    return b.run_id.localeCompare(a.run_id);
  });
  return runs;
}

function extractRelativeLinks(line) {
  const targets = [];
  MARKDOWN_LINK_RE.lastIndex = 0;
  let match;
  while ((match = MARKDOWN_LINK_RE.exec(line)) !== null) {
    let rawTarget = match[1].trim();
    if (rawTarget.startsWith("<") && rawTarget.endsWith(">")) {
      rawTarget = rawTarget.slice(1, -1);
    }
    const cleanTarget = rawTarget.split(/[?#]/, 1)[0];
    if (!cleanTarget) continue;
    if (/^[a-z][a-z0-9+.-]*:\/\//i.test(cleanTarget) || path.isAbsolute(cleanTarget)) {
      continue;
    }
    targets.push(cleanTarget);
  }
  return targets;
}

function splitTableRow(line) {
  const trimmed = line.trim();
  if (!trimmed.includes("|")) return null;
  const stripped = trimmed.replace(/^\|/, "").replace(/\|$/, "");
  return stripped.split(/(?<!\\)\|/).map((cell) => cell.trim());
}

/**
 * Extract relative Markdown links targeting `summary.json` or `REPORT.md` from a line.
 * @param {string} line
 * @returns {string[]}
 */
function extractRelativeManifestLinks(line) {
  return extractRelativeLinks(line).filter((target) => MANIFEST_OR_REPORT_PATH_RE.test(target));
}

/**
 * Lint static prose, comparison tables, and active generated summary blocks for:
 *   1. Competitor comparison rows lacking a dated public URL or `unverified` marker.
 *   2. Unbacked numeric speedup, latency, or `zero-allocation` claims without a
 *      relative link to a committed `summary.json` or `REPORT.md` that exists on disk.
 *   3. Pre-gate competition runs or runs older than `maxAgeDays` (default 90) cited
 *      in active summary blocks (`benchmark-summary`, `devmap-comparison-summary`,
 *      `devmap-readme-benchmarks`).
 *   4. Links to superseded accuracy runs or prose claiming `devmap suspects` passed
 *      when the latest committed accuracy run refutes it.
 *
 * @param {string} content
 * @param {string} relPath
 * @param {{ repoRoot?: string, maxAgeDays?: number, asOfDate?: string }} [options]
 * @returns {Array<{ file: string, line: number, rule: string, message: string }>}
 */
export function validateComparisonClaims(
  content,
  relPath,
  {
    repoRoot = REPO_ROOT,
    maxAgeDays = DEFAULT_MAX_RUN_AGE_DAYS,
    asOfDate = new Date().toISOString().slice(0, 10),
  } = {}
) {
  const lines = content.split(/\r?\n/);
  const active = new Array(lines.length).fill(false);
  /** @type {Array<string | null>} */
  const generatedBlockAt = new Array(lines.length).fill(null);

  let currentGenerated = null;
  /** @type {{ char: string, len: number } | null} */
  let fence = null;

  for (let i = 0; i < lines.length; i += 1) {
    const line = lines[i];
    if (currentGenerated) {
      if (GENERATED_END_RE.test(line)) {
        currentGenerated = null;
      } else {
        generatedBlockAt[i] = currentGenerated;
      }
      continue;
    }
    if (fence) {
      const closeRe = new RegExp(`^\\s*${fence.char}{${fence.len},}\\s*$`);
      if (closeRe.test(line)) {
        fence = null;
      }
      continue;
    }
    const genMatch = GENERATED_BEGIN_RE.exec(line);
    if (genMatch) {
      if (!GENERATED_END_RE.test(line)) {
        currentGenerated = genMatch[1];
      }
      continue;
    }
    const fenceMatch = FENCE_OPEN_RE.exec(line);
    if (fenceMatch) {
      fence = { char: fenceMatch[1][0], len: fenceMatch[1].length };
      continue;
    }
    active[i] = true;
  }

  /** @type {Array<{ file: string, line: number, rule: string, message: string }>} */
  const violations = [];
  /** @type {{ competitorCols: Array<{ index: number, header: string }> } | null} */
  let activeTable = null;
  const resolvedRepoRoot = path.resolve(repoRoot);
  const docDir = path.dirname(path.resolve(resolvedRepoRoot, relPath));
  const accuracyRuns = discoverAccuracyRuns(resolvedRepoRoot);
  const latestAccuracy = accuracyRuns[0] ?? null;
  const suspectsRefuted = latestAccuracy?.verdicts?.regression_suspects?.verdict === "REFUTED";

  for (let i = 0; i < lines.length; i += 1) {
    const line = lines[i];
    const blockId = generatedBlockAt[i];

    // Enforce pre-gate and 90-day freshness gates inside active summary blocks.
    if (blockId && ACTIVE_SUMMARY_BLOCKS.has(blockId)) {
      const seenRunIds = new Set();
      for (const target of extractRelativeLinks(line)) {
        const compMatch = COMPETITION_RUN_LINK_RE.exec(target);
        if (!compMatch) continue;
        const runId = compMatch[1];
        if (seenRunIds.has(runId)) continue;
        seenRunIds.add(runId);

        const runDate = resolveCompetitionRunDate(resolvedRepoRoot, runId);
        if (isPreGateCompetitionRun(runId, runDate)) {
          violations.push({
            file: relPath,
            line: i + 1,
            rule: "pre-gate-active-claim",
            message: `Active summary block "${blockId}" cites pre-gate run "${runId}" (${runDate ?? "unknown date"}); demote pre-gate baselines to historical archive sections only.`,
          });
        }
        if (runDate) {
          const age = ageInDaysUtc(runDate, asOfDate);
          if (age !== null && age > maxAgeDays) {
            violations.push({
              file: relPath,
              line: i + 1,
              rule: "stale-benchmark-run",
              message: `Active summary block "${blockId}" cites stale competition run "${runId}" (${runDate}, ${age} days old > ${maxAgeDays}-day limit as of ${asOfDate}).`,
            });
          }
        }
      }
    }

    if (!active[i]) {
      activeTable = null;
      continue;
    }

    // Enforce accuracy run freshness and verdict consistency on prose outside code fences.
    if (latestAccuracy) {
      const seenAccIds = new Set();
      for (const target of extractRelativeLinks(line)) {
        const accMatch = ACCURACY_RUN_LINK_RE.exec(target);
        if (!accMatch) continue;
        const accRunId = accMatch[1];
        if (seenAccIds.has(accRunId)) continue;
        seenAccIds.add(accRunId);
        if (accRunId !== latestAccuracy.run_id) {
          violations.push({
            file: relPath,
            line: i + 1,
            rule: "superseded-accuracy-run",
            message: `Links superseded accuracy run "${accRunId}" instead of latest committed accuracy run "${latestAccuracy.run_id}".`,
          });
        }
      }

      if (suspectsRefuted) {
        const nextLine = i + 1 < lines.length && active[i + 1] ? lines[i + 1] : "";
        const windowText = nextLine ? `${line} ${nextLine}` : line;
        const match = SUSPECTS_PASSED_RE.exec(windowText);
        if (match && match.index < line.length) {
          violations.push({
            file: relPath,
            line: i + 1,
            rule: "superseded-accuracy-verdict",
            message: `Claims regression suspects passed, contradicting latest accuracy run "${latestAccuracy.run_id}" where regression_suspects verdict is REFUTED.`,
          });
        }
      }
    }

    const trimmed = line.trim();

    if (
      !activeTable &&
      trimmed.includes("|") &&
      i + 1 < lines.length &&
      active[i + 1] &&
      TABLE_SEPARATOR_RE.test(lines[i + 1].trim())
    ) {
      const headers = splitTableRow(line) ?? [];
      const competitorCols = [];
      for (let colIdx = 0; colIdx < headers.length; colIdx += 1) {
        const header = headers[colIdx];
        if (!DEVMAP_OR_DIM_HEADER_RE.test(header) && COMPETITOR_HEADER_RE.test(header)) {
          competitorCols.push({ index: colIdx, header });
        }
      }
      activeTable = { competitorCols };
      i += 1; // skip separator row
      continue;
    }

    if (activeTable) {
      if (trimmed.length === 0 || !trimmed.includes("|")) {
        activeTable = null;
      } else if (activeTable.competitorCols.length > 0) {
        const cells = splitTableRow(line) ?? [];
        for (const col of activeTable.competitorCols) {
          const cell = cells[col.index] ?? "";
          const hasDatedSource = PUBLIC_URL_RE.test(cell) && INLINE_DATE_RE.test(cell);
          const hasUnverified = UNVERIFIED_MARKER_RE.test(cell);
          if (!hasDatedSource && !hasUnverified) {
            violations.push({
              file: relPath,
              line: i + 1,
              rule: "unsourced-competitor-claim",
              message: `Competitor column "${col.header}" must cite a dated public URL (https://... + YYYY-MM-DD) or explicitly state "unverified".`,
            });
          }
        }
      }
    }

    const hasZeroAlloc = ZERO_ALLOC_CLAIM_RE.test(line);
    const hasSpeedupOrLatency = SPEEDUP_CLAIM_RE.test(line) || (PERF_UNIT_RE.test(line) && PERF_CONTEXT_RE.test(line));
    if (hasZeroAlloc || hasSpeedupOrLatency) {
      const manifestLinks = extractRelativeManifestLinks(line);
      if (manifestLinks.length === 0) {
        violations.push({
          file: relPath,
          line: i + 1,
          rule: "unbacked-performance-claim",
          message: hasZeroAlloc
            ? 'Unbacked "zero-allocation" or 0-byte allocation claim outside generated benchmark blocks without a relative link to a committed summary.json or REPORT.md.'
            : "Unbacked numeric speedup or latency claim outside generated benchmark blocks without a relative link to a committed summary.json or REPORT.md.",
        });
      } else {
        for (const target of manifestLinks) {
          const resolved = path.resolve(docDir, target);
          const relFromRoot = path.relative(resolvedRepoRoot, resolved);
          const withinRepo =
            relFromRoot !== "" && !relFromRoot.startsWith("..") && !path.isAbsolute(relFromRoot);
          const existsOnDisk = withinRepo && fs.existsSync(resolved) && fs.statSync(resolved).isFile();
          if (!existsOnDisk) {
            violations.push({
              file: relPath,
              line: i + 1,
              rule: "broken-manifest-link",
              message: `Linked benchmark artifact "${target}" does not exist on disk (resolved relative to ${relPath}).`,
            });
          }
        }
      }
    }
  }

  return violations;
}

/**
 * Validate a canonical v1 benchmark summary manifest.
 * Throws an Error with a clear message if any required field is missing or invalid.
 *
 * @param {unknown} manifest
 * @param {string} [sourceLabel]
 */
export function validateManifest(manifest, sourceLabel = "manifest") {
  if (!manifest || typeof manifest !== "object" || Array.isArray(manifest)) {
    throw new Error(`${sourceLabel}: manifest must be a JSON object`);
  }
  const m = /** @type {Record<string, any>} */ (manifest);
  if (m.schema_version !== 1) {
    throw new Error(`${sourceLabel}: schema_version must be 1 (got ${JSON.stringify(m.schema_version)})`);
  }
  for (const field of ["run_id", "session_id", "title", "report_path"]) {
    if (typeof m[field] !== "string" || m[field].trim().length === 0) {
      throw new Error(`${sourceLabel}: missing or empty required string field "${field}"`);
    }
  }
  if (typeof m.run_date !== "string" || !DATE_RE.test(m.run_date)) {
    throw new Error(`${sourceLabel}: run_date must match YYYY-MM-DD (got ${JSON.stringify(m.run_date)})`);
  }
  if (!Array.isArray(m.raw_paths) || m.raw_paths.length === 0) {
    throw new Error(`${sourceLabel}: raw_paths must be a non-empty array`);
  }
  if (!Number.isInteger(m.repeat_count) || m.repeat_count < 1) {
    throw new Error(`${sourceLabel}: repeat_count must be an integer >= 1`);
  }
  if (typeof m.interleaved !== "boolean") {
    throw new Error(`${sourceLabel}: interleaved must be a boolean`);
  }
  if (!VALID_PRIMARY_STATS.has(m.primary_statistic)) {
    throw new Error(`${sourceLabel}: primary_statistic must be "min" or "median"`);
  }
  if (m.corpus_tier !== undefined && !VALID_CORPUS_TIERS.has(m.corpus_tier)) {
    throw new Error(`${sourceLabel}: corpus_tier must be "small" or "large" (got ${JSON.stringify(m.corpus_tier)})`);
  }
  if (
    m.devmap_store_schema !== undefined &&
    (!Number.isInteger(m.devmap_store_schema) || m.devmap_store_schema < 1)
  ) {
    throw new Error(
      `${sourceLabel}: devmap_store_schema must be an integer >= 1 (got ${JSON.stringify(m.devmap_store_schema)})`
    );
  }
  if (!m.tools || typeof m.tools !== "object" || Array.isArray(m.tools) || Object.keys(m.tools).length === 0) {
    throw new Error(`${sourceLabel}: tools must be a non-empty object`);
  }
  for (const [toolId, info] of Object.entries(m.tools)) {
    if (!info || typeof info !== "object" || typeof info.label !== "string" || typeof info.version !== "string") {
      throw new Error(`${sourceLabel}: tools.${toolId} must declare string label and version`);
    }
  }
  if (!Array.isArray(m.corpora) || m.corpora.length === 0) {
    throw new Error(`${sourceLabel}: corpora must be a non-empty array`);
  }
  for (const c of m.corpora) {
    if (!c || typeof c !== "object" || typeof c.name !== "string" || c.name.trim().length === 0) {
      throw new Error(`${sourceLabel}: every corpus entry must have a non-empty name`);
    }
  }
  if (!Array.isArray(m.metrics) || m.metrics.length === 0) {
    throw new Error(`${sourceLabel}: metrics must be a non-empty array`);
  }
  for (const [idx, row] of m.metrics.entries()) {
    if (!row || typeof row !== "object") {
      throw new Error(`${sourceLabel}: metrics[${idx}] must be an object`);
    }
    for (const f of ["corpus", "stage", "tool"]) {
      if (typeof row[f] !== "string" || row[f].length === 0) {
        throw new Error(`${sourceLabel}: metrics[${idx}].${f} must be a non-empty string`);
      }
    }
    if (!VALID_UNITS.has(row.unit)) {
      throw new Error(`${sourceLabel}: metrics[${idx}].unit "${row.unit}" is not supported`);
    }
    if (!Number.isInteger(row.n) || row.n < 1) {
      throw new Error(`${sourceLabel}: metrics[${idx}].n must be an integer >= 1`);
    }
    for (const numField of ["min", "median", "max"]) {
      if (typeof row[numField] !== "number" || !Number.isFinite(row[numField]) || row[numField] < 0) {
        throw new Error(`${sourceLabel}: metrics[${idx}].${numField} must be a non-negative finite number`);
      }
    }
    if (row.min > row.median + 1e-9 || row.median > row.max + 1e-9) {
      throw new Error(
        `${sourceLabel}: metrics[${idx}] violates min <= median <= max (${row.min}, ${row.median}, ${row.max})`
      );
    }
  }
  return m;
}

/**
 * Guard against mixing metrics from separate benchmark sessions or mismatched
 * corpora into one comparison table.
 *
 * @param {Array<{ session_id: string, corpora?: Array<{ name: string }> }>} items
 */
export function assertSameSession(items) {
  if (!Array.isArray(items) || items.length === 0) {
    throw new Error("assertSameSession requires at least one run or metric item");
  }
  const sessions = new Set(items.map((item) => item.session_id));
  if (sessions.size > 1) {
    throw new Error(
      `Cannot mix metrics from separate benchmark sessions (${[...sessions].join(", ")}) into a single comparison table`
    );
  }
  const corpusSignatures = new Set(
    items
      .filter((item) => Array.isArray(item.corpora))
      .map((item) =>
        item.corpora
          .map((c) => c.name)
          .slice()
          .sort()
          .join(",")
      )
  );
  if (corpusSignatures.size > 1) {
    throw new Error("Cannot mix metrics from different corpus sets into a single comparison table");
  }
}

/**
 * Format a numeric metric value with fixed precision.
 * @param {number} value
 * @param {string} unit
 * @param {number} [decimals]
 */
export function formatValue(value, unit, decimals) {
  const d = decimals ?? (unit === "ms" ? 1 : 2);
  if (unit === "B_instr") return `${value.toFixed(d)} B`;
  return `${value.toFixed(d)} ${unit}`;
}

/**
 * Format a metric's spread as `min / med / max <unit>`.
 * @param {{ min: number, median: number, max: number, unit: string }} metric
 * @param {number} [decimals]
 */
export function formatSpread(metric, decimals) {
  const d = decimals ?? (metric.unit === "ms" ? 1 : 2);
  const suffix = metric.unit === "B_instr" ? " B" : ` ${metric.unit}`;
  return `${metric.min.toFixed(d)} / ${metric.median.toFixed(d)} / ${metric.max.toFixed(d)}${suffix}`;
}

/**
 * Format a metric highlighting the primary statistic plus spread in parentheses.
 * @param {{ min: number, median: number, max: number, unit: string }} metric
 * @param {number} [decimals]
 * @param {boolean} [boldPrimary]
 * @param {"min" | "median"} [primary]
 */
export function formatPrimaryWithSpread(metric, decimals, boldPrimary = false, primary = "min") {
  const d = decimals ?? (metric.unit === "ms" ? 1 : 2);
  const unitSuffix = metric.unit === "B_instr" ? " B" : ` ${metric.unit}`;
  const mainVal = `${metric[primary].toFixed(d)}${unitSuffix}`;
  const lead = boldPrimary ? `**${mainVal}**` : mainVal;
  const spread =
    primary === "min"
      ? `med ${metric.median.toFixed(d)}, max ${metric.max.toFixed(d)}`
      : `min ${metric.min.toFixed(d)}, max ${metric.max.toFixed(d)}`;
  return `${lead} (${spread})`;
}

function readJson(filePath) {
  return JSON.parse(fs.readFileSync(filePath, "utf8"));
}

function readJsonl(filePath) {
  if (!fs.existsSync(filePath)) return [];
  const raw = fs.readFileSync(filePath, "utf8").trim();
  if (!raw) return [];
  return raw.split(/\r?\n/).filter(Boolean).map((line) => JSON.parse(line));
}

/**
 * Normalize the legacy 20260914-v0.2.2 summary.json + comparison.json +
 * semantics-audit.json into the canonical v1 manifest structure.
 *
 * @param {string} runDir
 */
function loadLegacyV022Run(runDir) {
  const runId = path.basename(runDir);
  const summaryRaw = readJson(path.join(runDir, "summary.json"));
  const compPath = path.join(runDir, "comparison.json");
  const comp = fs.existsSync(compPath) ? readJson(compPath) : null;
  const semPath = path.join(runDir, "semantics-audit.json");
  const sem = fs.existsSync(semPath) ? readJson(semPath) : null;
  const abMeasurements = readJsonl(path.join(runDir, "ab-measurements.jsonl"));
  const queryAb = readJsonl(path.join(runDir, "query-ab.jsonl"));

  const utc = comp?.generated_utc ?? "20260914T000000Z";
  const runDate = `${utc.slice(0, 4)}-${utc.slice(4, 6)}-${utc.slice(6, 8)}`;

  const corpusOrder = ["DevPrism", "DevCouncil", "GitPulse", "scholarlm"].filter(
    (name) => summaryRaw.summary && summaryRaw.summary[name]
  );
  const corpora = corpusOrder.map((name) => ({
    name,
    commit: (summaryRaw.corpus_commits?.[name] ?? "").slice(0, 8),
    files: comp?.devmap_graph?.[name]?.devmap_files_indexed ?? 0,
  }));

  const tools = {
    devmap: {
      label: "DevMap",
      version: comp?.devmap_version ?? "0.2.2",
      sha256: summaryRaw.tool_identities?.devmap?.sha256 ?? "",
      interface: "CLI",
    },
    codegraph: {
      label: "CodeGraph",
      version: "1.6.0",
      sha256: summaryRaw.tool_identities?.codegraph?.sha256 ?? "",
      interface: "CLI",
    },
    cbm: {
      label: "codebase-memory-mcp",
      version: "0.10.8",
      sha256: summaryRaw.tool_identities?.cbm?.sha256 ?? "",
      interface: "CLI (--persistence false)",
    },
    graphify: {
      label: "Graphify",
      version: "0.9.59",
      sha256: summaryRaw.tool_identities?.graphify?.sha256 ?? "",
      interface: "CLI (AST-only)",
    },
    gitnexus: {
      label: "GitNexus",
      version: "1.6.9",
      sha256: summaryRaw.tool_identities?.gitnexus?.sha256 ?? "",
      interface: "CLI",
    },
    gortex: {
      label: "Gortex",
      version: "0.64.3",
      sha256: summaryRaw.tool_identities?.gortex?.sha256 ?? "",
      interface: "resident daemon (log gate, n=1)",
    },
  };

  const stageMap = { cold: "cold", warm: "refresh", touch: "edit" };
  const toolOrder = ["devmap", "codegraph", "cbm", "graphify", "gitnexus"];
  const metrics = [];

  for (const corpus of corpusOrder) {
    const corpusData = summaryRaw.summary[corpus];
    for (const [rawStage, stage] of Object.entries(stageMap)) {
      for (const tool of toolOrder) {
        const cell = corpusData?.[tool]?.[rawStage];
        if (!cell) continue;
        const indexBytes = comp?.index_bytes?.[corpus]?.[tool];
        metrics.push({
          corpus,
          stage,
          tool,
          unit: "s",
          n: cell.n,
          min: cell.min,
          median: cell.median,
          max: cell.max,
          peak_rss_mib:
            typeof cell.peak_rss_bytes === "number" ? Math.round(cell.peak_rss_bytes / (1024 * 1024)) : null,
          store_mib: stage === "cold" && typeof indexBytes === "number" ? Math.round(indexBytes / (1024 * 1024)) : null,
        });
      }
    }
  }

  const manifest = validateManifest(
    {
      schema_version: 1,
      run_id: runId,
      run_date: runDate,
      session_id: runId,
      title: comp?.benchmark ?? "DevMap v0.2.2 vs five code-graph tools, four repositories",
      report_path: "REPORT.md",
      raw_paths: ["summary.json", "comparison.json", "measurements.jsonl", "semantics-audit.json"],
      host: comp?.method?.host ?? "Mac17,8",
      repeat_count: comp?.method?.repeats ?? 3,
      interleaved: Boolean(comp?.method?.interleaving),
      primary_statistic: "min",
      tools,
      corpora,
      metrics,
      notes: [
        "Gortex runs a resident daemon measured at its own query-ready log gate (n=1) and is not CLI-comparable on cold/refresh/edit.",
        "codebase-memory-mcp ran with --persistence false and standalone CLI invocations; persistent MCP latency was not measured.",
      ],
    },
    path.join(runId, "summary.json")
  );

  return {
    ...manifest,
    _extras: {
      gortex_gates: comp?.gortex_gates ?? [],
      index_bytes: comp?.index_bytes ?? {},
      semantics_audit: sem,
      ab_measurements: abMeasurements,
      query_ab: queryAb,
    },
  };
}

/**
 * Load a single competition run directory into a validated canonical v1 manifest.
 * @param {string} runDir
 */
export function loadRunManifest(runDir) {
  const summaryPath = path.join(runDir, "summary.json");
  if (!fs.existsSync(summaryPath)) {
    throw new Error(`Missing summary.json in ${runDir}`);
  }
  const raw = readJson(summaryPath);
  if (raw && raw.schema_version === 1) {
    return validateManifest(raw, summaryPath);
  }
  if (raw && typeof raw.summary === "object") {
    return loadLegacyV022Run(runDir);
  }
  throw new Error(`Unrecognized summary.json format in ${summaryPath}`);
}

/**
 * Discover all structured competition runs under competitionDir that carry
 * either a canonical v1 summary.json manifest (`schema_version === 1`) or the
 * legacy multi-repo summary.json + comparison.json format (e.g. 20260914-v0.2.2),
 * sorted newest-first by run_date then run_id.
 * @param {string} [competitionDir]
 */
export function discoverRuns(competitionDir = COMPETITION_DIR) {
  if (!fs.existsSync(competitionDir)) return [];
  const entries = fs.readdirSync(competitionDir, { withFileTypes: true });
  const runs = [];
  for (const entry of entries) {
    if (!entry.isDirectory()) continue;
    const dir = path.join(competitionDir, entry.name);
    const summaryPath = path.join(dir, "summary.json");
    if (!fs.existsSync(summaryPath)) continue;
    const raw = readJson(summaryPath);
    const isV1 = raw && raw.schema_version === 1;
    const isLegacyMultiRepo =
      raw && typeof raw.summary === "object" && fs.existsSync(path.join(dir, "comparison.json"));
    if (!isV1 && !isLegacyMultiRepo) continue;
    runs.push(loadRunManifest(dir));
  }
  runs.sort((a, b) => {
    if (a.run_date !== b.run_date) return b.run_date.localeCompare(a.run_date);
    return b.run_id.localeCompare(a.run_id);
  });
  return runs;
}

const RUN_ID_DATE_RE = /^(\d{4})(\d{2})(\d{2})/;

function deriveRunDateFromId(runId) {
  const m = RUN_ID_DATE_RE.exec(runId);
  if (!m) return "0000-00-00";
  return `${m[1]}-${m[2]}-${m[3]}`;
}

/**
 * Discover gated SCIP accuracy (`mode === "accuracy"`) and noise-gated latency
 * (`mode === "latency"`) runs under competitionDir, sorted newest-first.
 * @param {string} [competitionDir]
 */
export function discoverGatedRuns(competitionDir = COMPETITION_DIR) {
  if (!fs.existsSync(competitionDir)) return [];
  const entries = fs.readdirSync(competitionDir, { withFileTypes: true });
  const gated = [];
  for (const entry of entries) {
    if (!entry.isDirectory()) continue;
    const dir = path.join(competitionDir, entry.name);
    const summaryPath = path.join(dir, "summary.json");
    if (!fs.existsSync(summaryPath)) continue;
    const raw = readJson(summaryPath);
    if (!raw || typeof raw !== "object") continue;
    if (raw.mode !== "accuracy" && raw.mode !== "latency") continue;
    const runId = entry.name;
    const runDate = deriveRunDateFromId(runId);
    if (raw.mode === "accuracy") {
      if (!raw.cells || typeof raw.cells !== "object" || !Array.isArray(raw.tools)) {
        throw new Error(`${summaryPath}: accuracy summary must include "cells" object and "tools" array`);
      }
    } else if (raw.mode === "latency") {
      if (
        !raw.cells ||
        typeof raw.cells !== "object" ||
        !raw.comparisons ||
        typeof raw.comparisons !== "object" ||
        !raw.noise_floor ||
        !raw.load_gate
      ) {
        throw new Error(
          `${summaryPath}: latency summary must include "cells", "comparisons", "noise_floor", and "load_gate"`
        );
      }
    }
    gated.push({
      ...raw,
      run_id: runId,
      run_date: runDate,
      session_id: runId,
      report_path: fs.existsSync(path.join(dir, "REPORT.md")) ? "REPORT.md" : null,
    });
  }
  gated.sort((a, b) => {
    if (a.run_date !== b.run_date) return b.run_date.localeCompare(a.run_date);
    return b.run_id.localeCompare(a.run_id);
  });
  return gated;
}

const TOOL_LABELS = {
  devmap: "**DevMap**",
  devmap_b: "DevMap (B)",
  codegraph: "CodeGraph",
  cbm: "codebase-memory-mcp",
  gitnexus: "GitNexus",
  graphify: "Graphify",
  gortex: "Gortex",
  serena: "Serena",
  aider: "Aider",
  scip: "SCIP",
  codeql: "CodeQL",
  semgrep: "Semgrep",
};

function labelForTool(toolId) {
  return TOOL_LABELS[toolId] ?? toolId;
}

function formatStratumCell(stratum) {
  if (!stratum || typeof stratum !== "object") return "—";
  const { precision, recall, f1, unverified_cells: unv = 0, symbols = 0 } = stratum;
  if (typeof precision === "number" && typeof recall === "number" && typeof f1 === "number") {
    return `${precision.toFixed(3)} / ${recall.toFixed(3)} / ${f1.toFixed(3)}`;
  }
  if (unv > 0) return `— (${unv} unverified)`;
  if (symbols === 0) return "— (0 symbols)";
  return "—";
}

const IMPACT_ARMS = [
  ["devmap_impact", "**DevMap** `impact`, default answer size"],
  ["devmap_impact_all", "**DevMap** `impact`, answer limit raised like the peers'"],
  ["rg", "`rg` for the name (text search)"],
  ["peer_codegraph", "CodeGraph `impact`"],
  ["peer_codebase_memory_mcp", "codebase-memory-mcp `trace_path`"],
  ["peer_gitnexus", "GitNexus `impact`"],
  ["peer_graphify", "Graphify `affected`"],
  ["peer_gortex", "Gortex `query dependents`"],
  ["peer_semgrep", "Semgrep pattern on the name"],
];
const TEST_FILE_RE = /(^|\/)(tests?|__tests__|[^/]*Tests?)\/|_test\.|\.test\.|(^|\/)test_|Tests?\.(java|kt|swift)$/;

/** Render the blast-radius table of the latest accuracy run that measured peers. */
export function renderPeerImpactBlock(repoRoot = REPO_ROOT, relBase = "../../benchmarks/results/accuracy") {
  const accuracyDir = path.join(repoRoot, "benchmarks", "results", "accuracy");
  for (const { run_id: runId, run_date: runDate } of discoverAccuracyRuns(repoRoot)) {
    const file = (name) => path.join(accuracyDir, runId, name);
    if (!fs.existsSync(file("summary.json")) || !fs.existsSync(file("measurements.jsonl"))) continue;
    const overall = JSON.parse(fs.readFileSync(file("summary.json"), "utf8")).blast_radius?.overall ?? {};
    if (!Object.keys(overall).some((arm) => arm.startsWith("peer_"))) continue;
    const jsonLines = fs.readFileSync(file("measurements.jsonl"), "utf8").trim().split("\n").map((l) => JSON.parse(l));
    const measured = new Map(jsonLines.map((row) => [row.case_id, row]));
    const tests = JSON.parse(fs.readFileSync(file("blast_cases.json"), "utf8")).flatMap((c) =>
      c.ground_truth_caller_files.filter((f) => TEST_FILE_RE.test(f)).map((f) => [c.case_id, f]),
    );
    const pct = (value) => `${(value * 100).toFixed(1)}%`;
    const rows = IMPACT_ARMS.filter(([arm]) => overall[arm]).map(([arm, label]) => {
      const cell = overall[arm];
      const found = tests.filter(([id, f]) => measured.get(id)[arm].files.includes(f)).length;
      const answered = cell.ok_count ?? cell.cases - (cell.unavailable_count ?? 0);
      return `| ${label} | ${pct(cell.micro_recall)} | ${pct(cell.micro_precision)} | ${pct(cell.micro_f1)} | ${found} of ${tests.length} | ${answered} of ${cell.cases} |`;
    });
    return [
      `Run: \`${runId}\` (${runDate}). Raw data: [REPORT.md](${joinLink(relBase, runId, "REPORT.md")}) · [summary.json](${joinLink(relBase, runId, "summary.json")}) · [measurements.jsonl](${joinLink(relBase, runId, "measurements.jsonl")}).`,
      "",
      "| Tool | Affected files found | Precision | F1 | Affected test files found | Questions answered |",
      "|---|---:|---:|---:|---:|---:|",
      ...rows,
    ].join("\n");
  }
  return "No impact run with peers committed yet.";
}

/**
 * Render the SCIP-verified caller accuracy table block for docs/devmap/comparison.md.
 */
export function renderScipAccuracyBlock(accuracyRun, relCompBase = "../../benchmarks/results/competition") {
  if (!accuracyRun) {
    return [
      "| Tool | Transport | Direct P / R / F1 | Namesake P / R / F1 | Interface P / R / F1 | Unverified cells |",
      "|---|---|---|---|---|---:|",
      "| — | — | No SCIP accuracy run committed yet | — | — | 0 |",
    ].join("\n");
  }
  const repos = Array.isArray(accuracyRun.repositories) ? accuracyRun.repositories : [];
  assertSameSession([{ session_id: accuracyRun.session_id, corpora: repos.map((name) => ({ name })) }]);

  const links = [];
  if (accuracyRun.report_path) {
    links.push(`[REPORT.md](${joinLink(relCompBase, accuracyRun.run_id, accuracyRun.report_path)})`);
  }
  links.push(`[summary.json](${joinLink(relCompBase, accuracyRun.run_id, "summary.json")})`);
  links.push(`[accuracy.json](${joinLink(relCompBase, accuracyRun.run_id, "accuracy.json")})`);

  const cellEntries = Object.entries(accuracyRun.cells).sort(([a], [b]) => a.localeCompare(b));
  const multiRepo = repos.length > 1;
  const rows = [];
  for (const [cellKey, cell] of cellEntries) {
    const parts = cellKey.split("/");
    const repoName = parts[0] ?? "";
    const toolId = parts[1] ?? cellKey;
    const transport = (parts[2] ?? "").toUpperCase();
    const toolLabel = multiRepo ? `${labelForTool(toolId)} (${repoName})` : labelForTool(toolId);
    if (cell.status === "not_supported") {
      rows.push(`| ${toolLabel} | ${transport} | not supported | not supported | not supported | 0 |`);
      continue;
    }
    const strata = cell.by_stratum ?? {};
    const unverified = typeof cell.unverified_cells === "number" ? cell.unverified_cells : 0;
    rows.push(
      `| ${toolLabel} | ${transport} | ${formatStratumCell(strata.direct)} | ${formatStratumCell(strata.namesake)} | ${formatStratumCell(strata.interface)} | ${unverified} |`
    );
  }

  const pooled = (multiRepo ? pooledAccuracy(accuracyRun) : []).map(
    (r) =>
      `| ${labelForTool(r.tool)} | ${r.transport.toUpperCase()} | ${[r.precision, r.recall, r.f1]
        .map((v) => (v === null ? "—" : v.toFixed(3)))
        .join(" | ")} | ${r.unverified}/${r.symbols} |`
  );
  const skipped = Array.isArray(accuracyRun.skipped_tools) ? accuracyRun.skipped_tools : [];
  const lines = [
    `Session: \`${accuracyRun.session_id}\` (${accuracyRun.run_date}, corpus: ${repos.map((r) => `\`${r}\``).join(", ")}, measured: ${accuracyRun.tools.map((t) => `\`${t}\``).join(", ")}). Raw data: ${links.join(" · ")}.`,
    "",
    ...(pooled.length > 0
      ? [
          "All repositories pooled. A symbol a tool refused, or answered in a shape the harness cannot read, is unverified and leaves that tool's score, so read F1 together with the last column.",
          "",
          "| Tool | Transport | Precision | Recall | F1 | Unverified symbols |",
          "|---|---|---:|---:|---:|---:|",
          ...pooled,
          "",
          "By repository:",
          "",
        ]
      : []),
    "| Tool | Transport | Direct P / R / F1 | Namesake P / R / F1 | Interface P / R / F1 | Unverified cells |",
    "|---|---|---|---|---|---:|",
    ...rows,
  ];
  if (skipped.length > 0) {
    lines.push(
      "",
      `*Peers not asked in this run:* ${skipped.map((t) => `\`${t}\``).join(", ")}.`
    );
  }
  return lines.join("\n");
}

/**
 * Render the noise-gated latency table block for docs/devmap/comparison.md.
 */
export function renderNoiseGatedLatencyBlock(latencyRun, relCompBase = "../../benchmarks/results/competition") {
  if (!latencyRun) {
    return [
      "| Arm comparison | Scenario | Delta (ms) | 95% CI (ms) | A/A Noise Floor (mde_ms) | Load gate | Verdict |",
      "|---|---|---:|---:|---:|---|---|",
      "| — | — | — | — | — | — | No latency run committed yet |",
    ].join("\n");
  }
  const repos = Array.isArray(latencyRun.repositories) ? latencyRun.repositories : [];
  assertSameSession([{ session_id: latencyRun.session_id, corpora: repos.map((name) => ({ name })) }]);

  const links = [];
  if (latencyRun.report_path) {
    links.push(`[REPORT.md](${joinLink(relCompBase, latencyRun.run_id, latencyRun.report_path)})`);
  }
  links.push(`[summary.json](${joinLink(relCompBase, latencyRun.run_id, "summary.json")})`);
  links.push(`[latency.json](${joinLink(relCompBase, latencyRun.run_id, "latency.json")})`);

  const nf = latencyRun.noise_floor ?? {};
  const lg = latencyRun.load_gate ?? {};
  const loadGateLabel = lg.passed
    ? `passed (max ${lg.max_load}, 0 rejected)`
    : `failed (${lg.rounds_rejected ?? "?"} rejected)`;

  const compEntries = Object.entries(latencyRun.comparisons).sort(([a], [b]) => a.localeCompare(b));
  const rows = [];
  for (const [compKey, comp] of compEntries) {
    const [pairPart, scenario = ""] = compKey.split("/");
    const pairLabel = pairPart.replace(/_vs_/g, " vs ");
    const delta =
      typeof comp.delta_ms === "number"
        ? `${comp.delta_ms >= 0 ? "+" : ""}${comp.delta_ms.toFixed(1)}`
        : "—";
    const ci =
      Array.isArray(comp.ci95_delta_ms) && comp.ci95_delta_ms.length === 2
        ? `[${comp.ci95_delta_ms[0].toFixed(1)}, ${comp.ci95_delta_ms[1].toFixed(1)}]`
        : "—";
    const mde =
      typeof comp.noise_floor_mde_ms === "number"
        ? comp.noise_floor_mde_ms.toFixed(1)
        : typeof nf.mde_ms === "number"
          ? nf.mde_ms.toFixed(1)
          : "—";
    const verdict = comp.reason ? `**${comp.verdict}** (\`${comp.reason}\`)` : `**${comp.verdict}**`;
    rows.push(`| ${pairLabel} | \`${scenario}\` | ${delta} | ${ci} | ${mde} | ${loadGateLabel} | ${verdict} |`);
  }

  const skippedArms = Array.isArray(latencyRun.skipped_arms) ? latencyRun.skipped_arms : [];
  const nfSummary =
    nf.status === "calibrated" && typeof nf.mde_ms === "number"
      ? `calibrated (\`mde_ms=${nf.mde_ms.toFixed(1)}\`, \`mde_pct=${nf.mde_pct.toFixed(2)}%\`)`
      : `\`${nf.status ?? "unknown"}\``;
  const lines = [
    `Session: \`${latencyRun.session_id}\` (${latencyRun.run_date}, corpus: ${repos.map((r) => `\`${r}\``).join(", ")}, arms: ${(latencyRun.arms ?? []).map((a) => `\`${a}\``).join(", ")}, A/A noise floor: ${nfSummary}). Raw data: ${links.join(" · ")}.`,
    "",
    "| Arm comparison | Scenario | Delta (ms) | 95% CI (ms) | A/A Noise Floor (mde_ms) | Load gate | Verdict |",
    "|---|---|---:|---:|---:|---|---|",
    ...rows,
  ];
  if (skippedArms.length > 0) {
    lines.push(
      "",
      `*Skipped edit-capable peers (not installed on host):* ${skippedArms.map((t) => `\`${t}\``).join(", ")}.`
    );
  }
  return lines.join("\n");
}

function getMetric(run, corpus, stage, tool) {
  const found = run.metrics.find((m) => m.corpus === corpus && m.stage === stage && m.tool === tool);
  if (!found) {
    throw new Error(`Missing metric (${corpus}, ${stage}, ${tool}) in run ${run.run_id}`);
  }
  return found;
}

function ratioLabel(a, b) {
  if (a <= 0 || b <= 0) return "—";
  const r = a >= b ? a / b : b / a;
  return `${r.toFixed(r >= 10 ? 0 : 1)}×`;
}

function formatRatio(numerator, denominator) {
  if (denominator <= 0) return "—";
  const r = numerator / denominator;
  return r >= 10 ? `${r.toFixed(1)}×` : `${r.toFixed(2)}×`;
}

function joinLink(base, runId, relFile) {
  if (base === ".") return `${runId}/${relFile}`;
  return `${base}/${runId}/${relFile}`;
}

function rawLinksMarkdown(base, run) {
  const report = `[REPORT.md](${joinLink(base, run.run_id, run.report_path)})`;
  const summary = `[summary.json](${joinLink(base, run.run_id, "summary.json")})`;
  const provFile = run.raw_paths.includes("provenance.json")
    ? `[provenance.json](${joinLink(base, run.run_id, "provenance.json")})`
    : `[comparison.json](${joinLink(base, run.run_id, "comparison.json")})`;
  return `${report} · ${summary} · ${provFile}`;
}

function countWins(run, stage, toolA, toolB) {
  assertSameSession([run]);
  let aWins = 0;
  let bWins = 0;
  const factorsA = [];
  const factorsB = [];
  for (const corpus of run.corpora) {
    const mA = getMetric(run, corpus.name, stage, toolA);
    const mB = getMetric(run, corpus.name, stage, toolB);
    if (mA.min < mB.min) {
      aWins += 1;
      factorsA.push(mB.min / mA.min);
    } else if (mB.min < mA.min) {
      bWins += 1;
      factorsB.push(mA.min / mB.min);
    }
  }
  return {
    total: run.corpora.length,
    aWins,
    bWins,
    aFactorRange: factorsA.length ? [Math.min(...factorsA), Math.max(...factorsA)] : null,
    bFactorRange: factorsB.length ? [Math.min(...factorsB), Math.max(...factorsB)] : null,
  };
}

function summarizeOrbitQueries(orbitRun) {
  assertSameSession([orbitRun]);
  const symbols = [...new Set((orbitRun.queries ?? []).map((q) => q.symbol))];
  let devmapWins = 0;
  let orbitWins = 0;
  for (const sym of symbols) {
    const dm = orbitRun.queries.find((q) => q.symbol === sym && q.tool === "devmap");
    const ob = orbitRun.queries.find((q) => q.symbol === sym && q.tool === "orbit");
    if (!dm || !ob) continue;
    if (dm.median < ob.median) devmapWins += 1;
    else if (ob.median < dm.median) orbitWins += 1;
  }
  return { total: symbols.length, devmapWins, orbitWins };
}

function summarizeOrbitFootprint(orbitRun) {
  assertSameSession([orbitRun]);
  const storeFactors = [];
  let orbitSmallerStore = 0;
  let orbitLowerRss = 0;
  for (const c of orbitRun.corpora) {
    const dm = getMetric(orbitRun, c.name, "cold", "devmap");
    const ob = getMetric(orbitRun, c.name, "cold", "orbit");
    if (dm.store_mib && ob.store_mib) {
      storeFactors.push(dm.store_mib / ob.store_mib);
      if (ob.store_mib < dm.store_mib) orbitSmallerStore += 1;
    }
    if (dm.peak_rss_mib && ob.peak_rss_mib && ob.peak_rss_mib < dm.peak_rss_mib) {
      orbitLowerRss += 1;
    }
  }
  return {
    total: orbitRun.corpora.length,
    orbitSmallerStore,
    storeFactorMin: Math.min(...storeFactors),
    storeFactorMax: Math.max(...storeFactors),
    orbitLowerRss,
  };
}

function summarize1119InstructionRatios(run1119) {
  assertSameSession([run1119]);
  const ratios = [];
  for (const c of run1119.corpora) {
    const mainM = getMetric(run1119, c.name, "edit_instructions", "main");
    const orbitM = getMetric(run1119, c.name, "edit_instructions", "orbit");
    ratios.push(mainM.min / orbitM.min);
  }
  return {
    minRatio: Math.min(...ratios),
    maxRatio: Math.max(...ratios),
    corpusCount: run1119.corpora.length,
  };
}

const STAGES = [
  { key: "cold", label: "Cold index", digits: 2 },
  { key: "refresh", label: "Unchanged refresh", digits: 2 },
  { key: "edit", label: "One-file edit", digits: 0 },
  { key: "query_search", label: "CLI symbol search", digits: 0 },
  { key: "callers", label: "CLI callers", digits: 0 },
  { key: "mcp_search", label: "Warm MCP search", digits: 1 },
];

function isLargePeerStagesRun(run) {
  return Boolean(run && (run.corpus_tier === "large" || run.run_id.endsWith("-peer-stages-large")));
}

/** Newest small-tier run written by benchmarks/peer_stages.py. */
export function findSmallPeerStagesRun(runs) {
  return (
    runs.find(
      (r) =>
        r.corpus_tier === "small" ||
        (r.corpus_tier === undefined && r.run_id.endsWith("-peer-stages"))
    ) ?? null
  );
}

/**
 * Newest large-tier run written by benchmarks/peer_stages.py, falling back to
 * 20261224-parity-refresh when no large peer_stages run is present.
 */
export function findLargePeerStagesRun(runs) {
  const largePeer = runs.find((r) => isLargePeerStagesRun(r)) ?? null;
  if (largePeer) return largePeer;
  return runs.find((r) => r.run_id === "20261224-parity-refresh") ?? null;
}

/** Newest small-tier run written by benchmarks/peer_stages.py. */
function findPeerStagesRun(runs) {
  return findSmallPeerStagesRun(runs);
}

/** An accuracy run counts only if every oracle names the indexer binary it came from. */
export function hasVerifiedOracle(run) {
  const repos = Array.isArray(run.repositories) ? run.repositories : [];
  return (
    repos.length > 0 &&
    repos.every((repo) => {
      const indexers = run.oracles?.[repo] ?? [];
      return indexers.length > 0 && indexers.every((i) => /^[0-9a-f]{64}$/.test(i?.sha256 ?? ""));
    })
  );
}

const plainLabel = (toolId) => labelForTool(toolId).replaceAll("*", "");

/** "Gortex on 3, DevMap on 1": who had the lowest value on how many corpora. */
function leaders(corpora, valuesFor) {
  const wins = new Map();
  for (const corpus of corpora) {
    const ranked = valuesFor(corpus).sort((a, b) => a.value - b.value);
    if (ranked.length > 0) wins.set(ranked[0].tool, (wins.get(ranked[0].tool) ?? 0) + 1);
  }
  return [...wins.entries()]
    .sort((a, b) => b[1] - a[1] || a[0].localeCompare(b[0]))
    .map(([tool, n]) => `${plainLabel(tool)} on ${n}`)
    .join(", ");
}

/** Caller accuracy pooled over all repositories, per tool and transport. */
function pooledAccuracy(accuracyRun) {
  const pooled = new Map();
  for (const [key, cell] of Object.entries(accuracyRun.cells)) {
    const [, tool, transport] = key.split("/");
    if (cell.status === "not_supported") continue;
    const row = pooled.get(`${tool}/${transport}`) ?? {
      tool, transport, expected: 0, returned: 0, hits: 0, unverified: 0, symbols: 0,
    };
    row.expected += cell.expected;
    row.returned += cell.returned;
    row.hits += cell.true_positives;
    row.unverified += cell.unverified_cells;
    row.symbols += cell.symbols;
    pooled.set(`${tool}/${transport}`, row);
  }
  return [...pooled.values()]
    .map((r) => {
      const precision = r.returned ? r.hits / r.returned : null;
      const recall = r.expected ? r.hits / r.expected : null;
      return { ...r, precision, recall, f1: precision === null || recall === null ? null : (2 * precision * recall) / (precision + recall || 1) };
    })
    .sort((a, b) => (b.f1 ?? -1) - (a.f1 ?? -1) || `${a.tool}/${a.transport}`.localeCompare(`${b.tool}/${b.transport}`));
}

function peerStagesHeadline(run, relCompBase) {
  const names = run.corpora.map((c) => c.name);
  const lowest = (stage) =>
    leaders(names, (corpus) =>
      run.metrics.filter((m) => m.corpus === corpus && m.stage === stage).map((m) => ({ tool: m.tool, value: m.min }))
    );
  const smallest = leaders(names, (corpus) =>
    run.metrics
      .filter((m) => m.corpus === corpus && m.stage === "cold" && typeof m.store_mib === "number")
      .map((m) => ({ tool: m.tool, value: m.store_mib }))
  );
  const stageParts = STAGES.map((s) => {
    const win = lowest(s.key);
    return win ? `${s.label.replace(/^[A-Z](?=[a-z])/, (c) => c.toLowerCase())}: ${win}` : null;
  }).filter(Boolean);
  const isLarge = isLargePeerStagesRun(run);
  const fileCounts = run.corpora
    .map((c) => c.files)
    .filter((f) => typeof f === "number" && f > 0);
  const largeMeta =
    isLarge && fileCounts.length > 0
      ? `${fileCounts.map((f) => f.toLocaleString("en-US")).join("/")} files, `
      : "";
  const tierPrefix = isLarge ? " (large-repo)" : "";
  const storePart = smallest ? ` Smallest store: ${smallest}.` : "";
  return (
    `**${run.run_date}${tierPrefix}: ${Object.keys(run.tools).length} local tools on ${names.map((n) => `\`${n}\``).join(", ")} ` +
    `(${largeMeta}min of ${run.repeat_count} interleaved repetitions).** Lowest time by number of repositories: ` +
    `${stageParts.join("; ")}.${storePart} Raw data: ${rawLinksMarkdown(relCompBase, run)}.`
  );
}

function largeFallbackHeadline(run, relCompBase) {
  const corpus = run.corpora[0];
  const corpusName = corpus?.name ?? "large repo";
  const fileLabel = typeof corpus?.files === "number" ? `${corpus.files.toLocaleString("en-US")} files` : "large corpus";
  const measuredTools = new Set(run.metrics.map((m) => m.tool));
  const totalTools = Object.keys(run.tools).length;
  const stageLeader = (stage) => {
    const ranked = run.metrics
      .filter((m) => m.corpus === corpusName && m.stage === stage)
      .sort((a, b) => a.min - b.min);
    if (ranked.length === 0) return null;
    const top = ranked[0];
    const unit = top.unit;
    const digits = unit === "ms" ? 1 : 2;
    return `${plainLabel(top.tool)} (${top.min.toFixed(digits)} ${unit})`;
  };
  const smallestStore = run.metrics
    .filter((m) => m.corpus === corpusName && m.stage === "cold" && typeof m.store_mib === "number")
    .sort((a, b) => a.store_mib - b.store_mib)[0];
  const parts = [
    stageLeader("cold") && `cold index: ${stageLeader("cold")}`,
    stageLeader("edit") && `one-file edit: ${stageLeader("edit")}`,
    stageLeader("query_search") && `CLI symbol search: ${stageLeader("query_search")}`,
  ].filter(Boolean);
  const storePart = smallestStore
    ? ` Smallest store: ${plainLabel(smallestStore.tool)} (${Math.round(smallestStore.store_mib)} MiB).`
    : "";
  return (
    `**${run.run_date} (large-repo fallback): ${measuredTools.size} of ${totalTools} local tools measured on \`${corpusName}\` ` +
    `(${fileLabel}, min of ${run.repeat_count} interleaved repetitions).** Fastest: ${parts.join("; ")}.${storePart} ` +
    `Raw data: ${rawLinksMarkdown(relCompBase, run)}.`
  );
}

function accuracyHeadline(accuracyRun, relCompBase) {
  const best = new Map();
  for (const row of pooledAccuracy(accuracyRun)) {
    if (row.f1 !== null && !best.has(row.tool)) best.set(row.tool, row);
  }
  const ranked = [...best.values()].map(
    (r) => `${plainLabel(r.tool)} ${r.f1.toFixed(3)}${r.unverified ? ` (${r.unverified} of ${r.symbols} symbols unverified)` : ""}`
  );
  return (
    `**${accuracyRun.run_date}: direct-caller F1 against compiler indexes of ${accuracyRun.repositories.map((n) => `\`${n}\``).join(", ")}, ` +
    `better of CLI and MCP:** ${ranked.join(", ")}. Raw data: [REPORT.md](${joinLink(relCompBase, accuracyRun.run_id, "REPORT.md")}).`
  );
}

/** Headline bullets for the newest small-tier, large-tier, and accuracy peer runs. */
function peerHeadlines(runs, latestAccuracy, relCompBase) {
  const smallStages = findSmallPeerStagesRun(runs);
  const largeStages = findLargePeerStagesRun(runs);
  const largeLine =
    largeStages && largeStages !== smallStages
      ? isLargePeerStagesRun(largeStages)
        ? peerStagesHeadline(largeStages, relCompBase)
        : largeFallbackHeadline(largeStages, relCompBase)
      : null;
  return [
    smallStages && peerStagesHeadline(smallStages, relCompBase),
    largeLine,
    latestAccuracy && accuracyHeadline(latestAccuracy, relCompBase),
  ].filter(Boolean);
}

function renderSinglePeerStagesRun(run, relCompBase) {
  const lines = [
    `Session: \`${run.session_id}\` (${run.run_date}, ${run.host}). Each cell is the min of ${run.repeat_count} interleaved repetitions, with median and max in brackets. "—" means unverified or not applicable; the report says which. Raw data: ${rawLinksMarkdown(relCompBase, run)}.`,
  ];
  for (const corpus of run.corpora) {
    lines.push(
      "",
      `### ${corpus.name} (${corpus.files.toLocaleString("en-US")} files)`,
      "",
      `| Tool | ${STAGES.map((s) => `${s.label} (${STAGE_UNIT[s.key]})`).join(" | ")} | Store (MiB) | Peak RSS (MiB) |`,
      `|---|${STAGES.map(() => "---:|").join("")}---:|---:|`
    );
    for (const tool of Object.keys(run.tools)) {
      const find = (stage) => run.metrics.find((m) => m.corpus === corpus.name && m.stage === stage && m.tool === tool);
      const cells = STAGES.map(({ key, digits }) => {
        const m = find(key);
        return m ? `${m.min.toFixed(digits)} (${m.median.toFixed(digits)}, ${m.max.toFixed(digits)})` : "—";
      });
      const cold = find("cold");
      lines.push(`| ${labelForTool(tool)} | ${cells.join(" | ")} | ${cold?.store_mib ?? "—"} | ${cold?.peak_rss_mib ?? "—"} |`);
    }
  }
  if (run.notes?.length) lines.push("", ...run.notes.map((note) => `- ${note}`));
  return lines.join("\n");
}

/** Render the per-repository stage tables of the newest small-tier and large-tier peer_stages.py runs. */
export function renderPeerStagesBlock(runs, relCompBase = "../../benchmarks/results/competition") {
  const smallRun = findSmallPeerStagesRun(runs);
  const largeRun = findLargePeerStagesRun(runs);
  const largePeerRun = largeRun && isLargePeerStagesRun(largeRun) && largeRun !== smallRun ? largeRun : null;
  if (!smallRun && !largePeerRun) return "No peer stage run committed yet.";
  const sections = [];
  if (smallRun) sections.push(renderSinglePeerStagesRun(smallRun, relCompBase));
  if (largePeerRun) {
    sections.push(
      `### Large-repository suite (\`${largePeerRun.session_id}\`)\n\n${renderSinglePeerStagesRun(largePeerRun, relCompBase)}`
    );
  }
  return sections.join("\n\n");
}

const STAGE_UNIT = { cold: "s", refresh: "s", edit: "ms", query_search: "ms", callers: "ms", mcp_search: "ms" };

/**
 * Render the concise README.md benchmark summary block.
 */
export function renderReadmeSummaryBlock(
  runs,
  relCompBase = "benchmarks/results/competition",
  { latestAccuracy = null } = {}
) {
  const orbit1105 = runs.find((r) => r.run_id === "20261105-orbit");
  const orbit1119 = runs.find((r) => r.run_id === "20261119-orbit");
  if (!orbit1105) {
    throw new Error("Required run 20261105-orbit must be present");
  }

  const coldW = countWins(orbit1105, "cold", "devmap", "orbit");
  const refW = countWins(orbit1105, "refresh", "devmap", "orbit");
  const editW = countWins(orbit1105, "edit", "devmap", "orbit");
  const qSum = summarizeOrbitQueries(orbit1105);
  const fpSum = summarizeOrbitFootprint(orbit1105);
  const instr1119 = orbit1119 ? summarize1119InstructionRatios(orbit1119) : null;

  const schColdDm = getMetric(orbit1105, "scholarlm", "cold", "devmap");
  const schColdOrb = getMetric(orbit1105, "scholarlm", "cold", "orbit");
  const schRefDm = getMetric(orbit1105, "scholarlm", "refresh", "devmap");
  const schRefOrb = getMetric(orbit1105, "scholarlm", "refresh", "orbit");
  const schEditDm = getMetric(orbit1105, "scholarlm", "edit", "devmap");
  const schEditOrb = getMetric(orbit1105, "scholarlm", "edit", "orbit");

  const lines = [
    "- **Measured performance (including losses).** Benchmarks live in separate dated sessions and are never mixed across corpora or builds:",
    ...peerHeadlines(runs, latestAccuracy, relCompBase).map((line) => `  - ${line}`),
    `  - **${orbit1105.run_date} — DevMap 0.2.5 (schema 29) vs Orbit (\`${orbit1105.tools.orbit.version}\`), ${orbit1105.corpora.length} repositories, min of ${orbit1105.repeat_count} interleaved reps:** Orbit beat DevMap on **${coldW.bWins}/${coldW.total} cold indexes** (${coldW.bFactorRange[0].toFixed(1)}×–${coldW.bFactorRange[1].toFixed(1)}× faster), **${editW.bWins}/${editW.total} one-file edits** (${editW.bFactorRange[0].toFixed(1)}×–${editW.bFactorRange[1].toFixed(1)}× faster), **${qSum.orbitWins}/${qSum.total} symbol queries** (median of 5), **${fpSum.orbitSmallerStore}/${fpSum.total} store sizes** (${fpSum.storeFactorMin.toFixed(1)}×–${fpSum.storeFactorMax.toFixed(1)}× smaller), and **${fpSum.orbitLowerRss}/${fpSum.total} cold peak RSS** cells. DevMap led **${refW.aWins}/${refW.total} unchanged refreshes** (Orbit led \`scholarlm\` at ${schRefOrb.min.toFixed(2)} s vs ${schRefDm.min.toFixed(2)} s) and \`scholarlm\` cold index (${schColdDm.min.toFixed(2)} s vs ${schColdOrb.min.toFixed(2)} s) and one-file edit (${schEditDm.min.toFixed(2)} s vs ${schEditOrb.min.toFixed(2)} s).${
      instr1119
        ? ` In the ${orbit1119.run_date} follow-up on ${instr1119.corpusCount} repos, DevMap \`290e355b\` retired **${instr1119.minRatio.toFixed(1)}×–${instr1119.maxRatio.toFixed(1)}×** Orbit's instructions on one-file edits.`
        : ""
    } Raw data: ${rawLinksMarkdown(relCompBase, orbit1105)}.`,
    "  - Full per-tool tables, min/median/max spreads, historical pre-gate archive (`20260914-v0.2.2`), and methodology: [DevMap benchmark comparison](docs/devmap/comparison.md) · [Competition run index](benchmarks/results/competition/README.md).",
  ];
  return lines.join("\n");
}

/**
 * Render the Short Answer block for docs/devmap/comparison.md.
 */
export function renderComparisonSummaryBlock(
  runs,
  relCompBase = "../../benchmarks/results/competition",
  { latestAccuracy = null } = {}
) {
  const orbit1105 = runs.find((r) => r.run_id === "20261105-orbit");
  const orbit1119 = runs.find((r) => r.run_id === "20261119-orbit");
  if (!orbit1105) {
    throw new Error("Required run 20261105-orbit must be present");
  }
  const coldW = countWins(orbit1105, "cold", "devmap", "orbit");
  const refW = countWins(orbit1105, "refresh", "devmap", "orbit");
  const editW = countWins(orbit1105, "edit", "devmap", "orbit");
  const qSum = summarizeOrbitQueries(orbit1105);
  const fpSum = summarizeOrbitFootprint(orbit1105);
  const instr1119 = orbit1119 ? summarize1119InstructionRatios(orbit1119) : null;

  return [
    `**Short answer (separate dated sessions — do not mix numbers across sessions or corpora):**`,
    "",
    ...peerHeadlines(runs, latestAccuracy, relCompBase).map((line) => `- ${line}`),
    `- **Latest Orbit session (${orbit1105.run_date}, DevMap 0.2.5 schema 29 vs \`${orbit1105.tools.orbit.version}\`, ${orbit1105.corpora.length} repositories, min of ${orbit1105.repeat_count} interleaved reps):** Orbit beat DevMap 0.2.5 on **${coldW.bWins}/${coldW.total} cold indexes** (${coldW.bFactorRange[0].toFixed(1)}×–${coldW.bFactorRange[1].toFixed(1)}× faster), **${editW.bWins}/${editW.total} one-file edits** (${editW.bFactorRange[0].toFixed(1)}×–${editW.bFactorRange[1].toFixed(1)}× faster), **${qSum.orbitWins}/${qSum.total} symbol queries** (median of 5), **${fpSum.orbitSmallerStore}/${fpSum.total} store sizes** (${fpSum.storeFactorMin.toFixed(1)}×–${fpSum.storeFactorMax.toFixed(1)}× smaller), and **${fpSum.orbitLowerRss}/${fpSum.total} cold peak RSS** cells. DevMap 0.2.5 led **${refW.aWins}/${refW.total} unchanged refreshes** (Orbit led \`scholarlm\` 0.17 s vs 0.34 s) and \`scholarlm\` cold index (7.39 s vs 10.70 s) and one-file edit (3.20 s vs 18.08 s).${
      instr1119
        ? ` In the ${orbit1119.run_date} follow-up (${instr1119.corpusCount} repos), DevMap \`290e355b\` retired **${instr1119.minRatio.toFixed(1)}×–${instr1119.maxRatio.toFixed(1)}×** Orbit's instructions on one-file edits.`
        : ""
    } Sources: ${rawLinksMarkdown(relCompBase, orbit1105)}.`,
  ].join("\n");
}

/**
 * Render the 2026-09-14 v0.2.2 4-repository indexing summary table.
 */
export function renderV022IndexingBlock(v022Run, relCompBase = "../../benchmarks/results/competition") {
  assertSameSession([v022Run]);
  const stages = [
    { key: "cold", label: "Cold index" },
    { key: "refresh", label: "Unchanged refresh" },
    { key: "edit", label: "One file changed" },
  ];
  const competitors = ["codegraph", "cbm", "gitnexus", "graphify"];

  const rows = [];
  for (const st of stages) {
    const dmMetrics = v022Run.corpora.map((c) => getMetric(v022Run, c.name, st.key, "devmap"));
    const minLow = Math.min(...dmMetrics.map((m) => m.min));
    const minHigh = Math.max(...dmMetrics.map((m) => m.min));
    const maxHigh = Math.max(...dmMetrics.map((m) => m.max));

    const ratios = [];
    let devmapWinsAll = true;
    let codegraphWinsAll = true;
    for (const c of v022Run.corpora) {
      const dm = getMetric(v022Run, c.name, st.key, "devmap");
      const cg = getMetric(v022Run, c.name, st.key, "codegraph");
      if (cg.min >= dm.min) codegraphWinsAll = false;
      for (const comp of competitors) {
        const cm = getMetric(v022Run, c.name, st.key, comp);
        if (cm.min < dm.min) devmapWinsAll = false;
        ratios.push(cm.min / dm.min);
      }
    }
    const minRatio = Math.min(...ratios);
    const maxRatio = Math.max(...ratios);

    const outcome = devmapWinsAll
      ? `**Fastest on all ${v022Run.corpora.length}**, by ${minRatio.toFixed(1)}× to ${Math.round(maxRatio)}×`
      : codegraphWinsAll
        ? `**Not fastest** — CodeGraph wins all ${v022Run.corpora.length}`
        : "Mixed across corpora";

    rows.push(
      `| ${st.label} | ${minLow.toFixed(3)} s – ${minHigh.toFixed(3)} s | up to ${maxHigh.toFixed(3)} s | ${outcome} |`
    );
  }

  return [
    PRE_GATE_V022_DISCLAIMER,
    "",
    `Session: \`${v022Run.session_id}\` (${v022Run.run_date}, \`${v022Run.tools.devmap.version}\`, min of ${v022Run.repeat_count} interleaved repeats across ${v022Run.corpora.map((c) => `${c.name} (${c.files.toLocaleString("en-US")} files)`).join(", ")}). Raw data: ${rawLinksMarkdown(relCompBase, v022Run)}.`,
    "",
    "| Stage | DevMap 0.2.2 min across corpora | Max rep observed | Standalone-CLI result |",
    "|---|---:|---:|---|",
    ...rows,
  ].join("\n");
}

/**
 * Render the 2026-09-14 v0.2.2 head-to-head table on DevCouncil with min/med/max spread.
 */
export function renderV022DevCouncilMatrixBlock(v022Run, relCompBase = "../../benchmarks/results/competition") {
  assertSameSession([v022Run]);
  const corpus = "DevCouncil";
  const toolOrder = ["devmap", "codegraph", "cbm", "graphify", "gitnexus"];

  const callerPairs = {
    devmap: "**5/5**",
    codegraph: "3/5",
    cbm: "**5/5**",
    graphify: "3/5",
    gitnexus: "3/5",
    gortex: "4/5",
  };

  // Determine per-stage winner among standalone CLIs
  const bestMin = {};
  for (const stage of ["cold", "refresh", "edit"]) {
    bestMin[stage] = Math.min(...toolOrder.map((t) => getMetric(v022Run, corpus, stage, t).min));
  }
  const bestStore = Math.min(
    ...toolOrder
      .map((t) => getMetric(v022Run, corpus, "cold", t).store_mib)
      .filter((v) => typeof v === "number")
  );
  const bestRss = Math.min(
    ...["devmap", "codegraph", "graphify", "gitnexus"]
      .map((t) => getMetric(v022Run, corpus, "cold", t).peak_rss_mib)
      .filter((v) => typeof v === "number")
  );

  const rows = [];
  for (const toolId of toolOrder) {
    const info = v022Run.tools[toolId];
    const cold = getMetric(v022Run, corpus, "cold", toolId);
    const ref = getMetric(v022Run, corpus, "refresh", toolId);
    const edit = getMetric(v022Run, corpus, "edit", toolId);
    const label = toolId === "devmap" ? `**${info.label}**` : info.label;
    const version = toolId === "devmap" ? "0.2.2" : info.version;
    const rssCell =
      toolId === "cbm"
        ? "—"
        : cold.peak_rss_mib === bestRss
          ? `**${cold.peak_rss_mib} MiB**`
          : `${cold.peak_rss_mib} MiB`;
    const storeCell =
      typeof cold.store_mib !== "number"
        ? "—"
        : cold.store_mib === bestStore
          ? `**${cold.store_mib} MiB**`
          : `${cold.store_mib} MiB`;

    rows.push(
      `| ${label} | ${version} | ${formatPrimaryWithSpread(cold, 3, cold.min === bestMin.cold)} | ${formatPrimaryWithSpread(ref, 3, ref.min === bestMin.refresh)} | ${formatPrimaryWithSpread(edit, 3, edit.min === bestMin.edit)} | ${rssCell} | ${storeCell} | ${callerPairs[toolId]} |`
    );
  }

  const gortexGate = (v022Run._extras?.gortex_gates ?? []).find((g) => g.repo === corpus);
  const gortexStoreMib = gortexGate ? Math.round(gortexGate.database_bytes / (1024 * 1024)) : null;
  if (gortexGate) {
    rows.push(
      `| Gortex | ${v022Run.tools.gortex.version} | ${gortexGate.query_ready_seconds.toFixed(1)} s to query-ready (daemon, n=1) | — | — | — | ${gortexStoreMib} MiB | ${callerPairs.gortex} |`
    );
  }

  return [
    PRE_GATE_V022_DISCLAIMER,
    "",
    `Session: \`${v022Run.session_id}\` (${v022Run.run_date}, ${corpus} corpus, min of ${v022Run.repeat_count} interleaved repeats; spread shows median and max). Raw data: ${rawLinksMarkdown(relCompBase, v022Run)}.`,
    "",
    "| Tool | Version | Cold index (min; spread) | Unchanged refresh (min; spread) | Single-file edit (min; spread) | Peak RSS | Index size | Caller pairs |",
    "|---|---|---:|---:|---:|---:|---:|---:|",
    ...rows,
  ].join("\n");
}

function summarizeV022Ab(v022Run) {
  assertSameSession([v022Run]);
  const ab = v022Run._extras?.ab_measurements ?? [];
  const queryAb = v022Run._extras?.query_ab ?? [];
  if (ab.length === 0) return null;

  const repos = v022Run.corpora.map((c) => c.name);
  const statFor = (rows, field) => {
    const vals = rows.map((r) => r[field]).sort((a, b) => a - b);
    const min = vals[0];
    const max = vals[vals.length - 1];
    const median = vals[Math.floor(vals.length / 2)];
    return { min, median, max, spread: max - min };
  };

  const coldRatios = [];
  const storeShrinkPcts = [];
  const editWins = [];
  const warmRegressions = [];
  let allGraphsIdentical = true;

  for (const repo of repos) {
    const v1 = ab.filter((r) => r.repo === repo && r.binary === "v0.2.1");
    const v2 = ab.filter((r) => r.repo === repo && r.binary === "v0.2.2");
    if (v1.length === 0 || v2.length === 0) continue;

    const cold1 = statFor(v1, "cold");
    const cold2 = statFor(v2, "cold");
    coldRatios.push(cold1.min / cold2.min);

    const edit1 = statFor(v1, "touch");
    const edit2 = statFor(v2, "touch");
    if (edit1.min - edit2.min > Math.max(edit1.spread, edit2.spread)) {
      editWins.push({ repo, ratio: edit1.min / edit2.min });
    }

    const warm1 = statFor(v1, "warm");
    const warm2 = statFor(v2, "warm");
    if (warm2.min - warm1.min > Math.max(warm1.spread, warm2.spread)) {
      warmRegressions.push({
        repo,
        pct: ((warm2.min - warm1.min) / warm1.min) * 100,
        deltaMs: (warm2.min - warm1.min) * 1000,
      });
    }

    const st1 = v1[0].cold_store_bytes;
    const st2 = v2[0].cold_store_bytes;
    storeShrinkPcts.push(((st1 - st2) / st1) * 100);

    const identical =
      v1[0].files_indexed === v2[0].files_indexed &&
      v1[0].symbols === v2[0].symbols &&
      v1[0].edges === v2[0].edges &&
      v1[0].dead_candidates === v2[0].dead_candidates &&
      v1[0].communities === v2[0].communities;
    if (!identical) allGraphsIdentical = false;
  }

  let allQueriesWithinSpread = true;
  if (queryAb.length > 0) {
    const keys = [...new Set(queryAb.map((r) => `${r.op}:${r.symbol}`))];
    for (const key of keys) {
      const [op, sym] = key.split(":");
      const q1 = statFor(
        queryAb.filter((r) => r.binary === "v0.2.1" && r.op === op && r.symbol === sym),
        "seconds"
      );
      const q2 = statFor(
        queryAb.filter((r) => r.binary === "v0.2.2" && r.op === op && r.symbol === sym),
        "seconds"
      );
      if (Math.abs(q2.median - q1.median) > Math.max(q1.spread, q2.spread)) {
        allQueriesWithinSpread = false;
      }
    }
  }

  return {
    corpusCount: repos.length,
    coldMinRatio: Math.min(...coldRatios),
    coldMaxRatio: Math.max(...coldRatios),
    storeMinPct: Math.floor(Math.min(...storeShrinkPcts)),
    storeMaxPct: Math.ceil(Math.max(...storeShrinkPcts)),
    editWins,
    warmRegressions,
    allGraphsIdentical,
    allQueriesWithinSpread,
    hasQueryAb: queryAb.length > 0,
  };
}

/**
 * Render the historical v0.2.1 -> v0.2.2 controlled A/B summary block for docs/devmap/comparison.md.
 */
export function renderV022AbSummaryBlock(v022Run, relCompBase = "../../benchmarks/results/competition") {
  assertSameSession([v022Run]);
  const abSum = summarizeV022Ab(v022Run);
  const abLinks = [
    rawLinksMarkdown(relCompBase, v022Run),
    `[ab-measurements.jsonl](${joinLink(relCompBase, v022Run.run_id, "ab-measurements.jsonl")})`,
    `[query-ab.jsonl](${joinLink(relCompBase, v022Run.run_id, "query-ab.jsonl")})`,
  ].join(" · ");

  if (!abSum) {
    return [
      PRE_GATE_V022_DISCLAIMER,
      "",
      `Session: \`${v022Run.session_id}\` (${v022Run.run_date}). Controlled v0.2.1 → v0.2.2 A/B raw JSONL files were not present; see ${rawLinksMarkdown(relCompBase, v022Run)}.`,
    ].join("\n");
  }

  const editSummary =
    abSum.editWins.length > 0
      ? abSum.editWins.map((w) => `**${w.ratio.toFixed(2)}× faster** on \`${w.repo}\``).join(", ") +
        "; within spread elsewhere"
      : "within measurement spread on all corpora";

  const warmSummary =
    abSum.warmRegressions.length > 0
      ? abSum.warmRegressions
          .map((r) => `**+${r.pct.toFixed(1)}% slower** on \`${r.repo}\` (a real regression, ~${Math.round(r.deltaMs)} ms)`)
          .join("; ")
      : "within measurement spread on all corpora";

  const querySummary = abSum.allQueriesWithinSpread
    ? "**unchanged** — every cell within measurement spread"
    : "mixed across query cells";

  return [
    PRE_GATE_V022_DISCLAIMER,
    "",
    `Session: \`${v022Run.session_id}\` (${v022Run.run_date}, alternating v0.2.1 vs v0.2.2 on the same ${abSum.corpusCount} corpora in one session). Raw data: ${abLinks}.`,
    "",
    "| Dimension | v0.2.1 → v0.2.2 (historical A/B) |",
    "|---|---|",
    `| Cold index | **${abSum.coldMinRatio.toFixed(2)}–${abSum.coldMaxRatio.toFixed(2)}× faster** on all ${abSum.corpusCount} repositories |`,
    `| One-file edit | ${editSummary} |`,
    `| Store on disk | **${abSum.storeMinPct}–${abSum.storeMaxPct}% smaller** on all ${abSum.corpusCount} |`,
    `| Extracted graph | **${abSum.allGraphsIdentical ? "identical" : "changed"}** on all ${abSum.corpusCount} |`,
    `| Query latency | ${querySummary} |`,
    `| Unchanged refresh | ${warmSummary} |`,
    "",
    "The query row matters for anyone reading across reports: raw cross-report numbers appear to show a large query speedup against the prior single-corpus report, while the controlled same-session A/B shows none — the difference was campaign conditions, not the release.",
  ].join("\n");
}

/**
 * Render the historical v0.2.2 headline summary paragraph for competition/README.md
 * and docs/devmap/README.md.
 */
export function renderV022HeadlinesBlock(v022Run, relCompBase = ".") {
  assertSameSession([v022Run]);
  const abSum = summarizeV022Ab(v022Run);
  const schDm = getMetric(v022Run, "scholarlm", "cold", "devmap");
  const schGr = getMetric(v022Run, "scholarlm", "cold", "graphify");
  const editVsCg = countWins(v022Run, "edit", "devmap", "codegraph");

  const lines = [PRE_GATE_V022_DISCLAIMER, ""];
  if (abSum) {
    const editClause =
      abSum.editWins.length > 0
        ? abSum.editWins.map((w) => `\`${w.repo}\`'s one-file edit **${w.ratio.toFixed(2)}× faster**`).join(", ")
        : "one-file edit within spread";
    const regClause =
      abSum.warmRegressions.length > 0
        ? abSum.warmRegressions
            .map((r) => `\`${r.repo}\`'s unchanged refresh (+${r.pct.toFixed(1)}%, ~${Math.round(r.deltaMs)} ms)`)
            .join(", ")
        : "no unchanged-refresh regressions";
    lines.push(
      `**Historical v0.2.2 headlines (\`${v022Run.session_id}\`, ${v022Run.run_date}):** In the controlled same-session v0.2.1 → v0.2.2 A/B, cold indexing was **${abSum.coldMinRatio.toFixed(2)}–${abSum.coldMaxRatio.toFixed(2)}× faster**, ${editClause}, and the store was **${abSum.storeMinPct}–${abSum.storeMaxPct}% smaller** for an **${abSum.allGraphsIdentical ? "identical" : "updated"}** extracted graph on all ${abSum.corpusCount} corpora — while **query latency and caller accuracy were unchanged** (every query A/B cell fell within measurement spread, showing that apparent cross-report query speedups came from campaign conditions). Against those gains sit one measured regression (${regClause}) and two areas where DevMap did not lead: Graphify used less cold peak RSS on \`scholarlm\` (${schGr.peak_rss_mib} MiB vs ${schDm.peak_rss_mib} MiB), and CodeGraph won one-file edits on **${editVsCg.bWins}/${editVsCg.total} corpora**. Sources: ${rawLinksMarkdown(relCompBase, v022Run)} · [ab-measurements.jsonl](${joinLink(relCompBase, v022Run.run_id, "ab-measurements.jsonl")}) · [query-ab.jsonl](${joinLink(relCompBase, v022Run.run_id, "query-ab.jsonl")}).`
    );
  } else {
    lines.push(
      `**Historical v0.2.2 headlines (\`${v022Run.session_id}\`, ${v022Run.run_date}):** Graphify used less cold peak RSS on \`scholarlm\` (${schGr.peak_rss_mib} MiB vs ${schDm.peak_rss_mib} MiB), and CodeGraph won one-file edits on **${editVsCg.bWins}/${editVsCg.total} corpora**. Sources: ${rawLinksMarkdown(relCompBase, v022Run)}.`
    );
  }
  return lines.join("\n");
}

/**
 * Render the 2026-11-05 Orbit session tables (indexing, footprint, and queries).
 */
export function renderOrbit20261105Block(orbitRun, relCompBase = "../../benchmarks/results/competition") {
  assertSameSession([orbitRun]);
  const coldW = countWins(orbitRun, "cold", "devmap", "orbit");
  const refW = countWins(orbitRun, "refresh", "devmap", "orbit");
  const editW = countWins(orbitRun, "edit", "devmap", "orbit");
  const qSum = summarizeOrbitQueries(orbitRun);
  const fpSum = summarizeOrbitFootprint(orbitRun);

  const indexRows = [];
  for (const c of orbitRun.corpora) {
    for (const stage of ["cold", "refresh", "edit"]) {
      const s29 = getMetric(orbitRun, c.name, stage, "devmap");
      const s27 = getMetric(orbitRun, c.name, stage, "devmap_old");
      const orb = getMetric(orbitRun, c.name, stage, "orbit");
      const s29Wins = s29.min < orb.min;
      const orbWins = orb.min < s29.min;
      const winner = orbWins
        ? `Orbit (${ratioLabel(s29.min, orb.min)})`
        : s29Wins
          ? `DevMap s29 (${ratioLabel(orb.min, s29.min)})`
          : "Tie";
      indexRows.push(
        `| ${c.name} | ${stage} | ${formatPrimaryWithSpread(s29, 2, s29Wins)} | ${formatPrimaryWithSpread(s27, 2, false)} | ${formatPrimaryWithSpread(orb, 2, orbWins)} | ${winner} |`
      );
    }
  }

  const footprintRows = [];
  for (const c of orbitRun.corpora) {
    const s29 = getMetric(orbitRun, c.name, "cold", "devmap");
    const s27 = getMetric(orbitRun, c.name, "cold", "devmap_old");
    const orb = getMetric(orbitRun, c.name, "cold", "orbit");
    const s29Rss = s29.peak_rss_mib;
    const orbRss = orb.peak_rss_mib;
    footprintRows.push(
      `| ${c.name} | ${s29.store_mib} MiB | ${s27.store_mib} MiB | **${orb.store_mib} MiB** (${formatRatio(s29.store_mib, orb.store_mib)} smaller) | ${s29Rss < orbRss ? `**${s29Rss} MiB**` : `${s29Rss} MiB`} | ${orbRss < s29Rss ? `**${orbRss} MiB**` : `${orbRss} MiB`} |`
    );
  }

  const symbols = [...new Set((orbitRun.queries ?? []).map((q) => q.symbol))];
  const queryRows = [];
  for (const sym of symbols) {
    const s29 = orbitRun.queries.find((q) => q.symbol === sym && q.tool === "devmap");
    const s27 = orbitRun.queries.find((q) => q.symbol === sym && q.tool === "devmap_old");
    const orb = orbitRun.queries.find((q) => q.symbol === sym && q.tool === "orbit");
    if (!s29 || !s27 || !orb) continue;
    const s29Wins = s29.median < orb.median;
    const orbWins = orb.median < s29.median;
    const winner = orbWins ? "Orbit" : s29Wins ? "DevMap s29" : "Tie";
    queryRows.push(
      `| \`${sym}\` (${s29.corpus}) | ${formatPrimaryWithSpread(s29, 1, s29Wins, "median")} | ${formatPrimaryWithSpread(s27, 1, false, "median")} | ${formatPrimaryWithSpread(orb, 1, orbWins, "median")} | ${winner} |`
    );
  }

  return [
    `Session: \`${orbitRun.session_id}\` (${orbitRun.run_date}, ${orbitRun.host}). **Separate session and corpora from \`20260914-v0.2.2\` — do not compare cells across sessions.**`,
    "",
    `- **Arms:** DevMap schema 29 (\`${orbitRun.tools.devmap.version}\`), DevMap schema 27 (\`${orbitRun.tools.devmap_old.version}\`), Orbit (\`${orbitRun.tools.orbit.version}\`).`,
    `- **Statistic:** minimum of ${orbitRun.repeat_count} interleaved repeats for indexing (median and max shown in spread); median of 5 cold CLI invocations for queries.`,
    `- **Outcome summary:** Orbit beat DevMap schema 29 on **${coldW.bWins}/${coldW.total} cold indexes** (${coldW.bFactorRange[0].toFixed(1)}×–${coldW.bFactorRange[1].toFixed(1)}× faster), **${editW.bWins}/${editW.total} one-file edits** (${editW.bFactorRange[0].toFixed(1)}×–${editW.bFactorRange[1].toFixed(1)}× faster), **${qSum.orbitWins}/${qSum.total} symbol queries**, **${fpSum.orbitSmallerStore}/${fpSum.total} store sizes** (${fpSum.storeFactorMin.toFixed(1)}×–${fpSum.storeFactorMax.toFixed(1)}× smaller), and **${fpSum.orbitLowerRss}/${fpSum.total} cold peak RSS** cells. DevMap schema 29 led **${refW.aWins}/${refW.total} unchanged refreshes** and \`scholarlm\` cold index and one-file edit.`,
    `- **Raw data:** ${rawLinksMarkdown(relCompBase, orbitRun)}.`,
    "",
    "### Indexing: DevMap 0.2.5 vs Orbit (min of 5 interleaved reps; med, max spread)",
    "",
    "| Repo | Stage | DevMap schema 29 | DevMap schema 27 | Orbit | Winner (s29 vs Orbit) |",
    "|---|---|---:|---:|---:|---|",
    ...indexRows,
    "",
    "### Store size and cold peak RSS",
    "",
    "| Repo | Schema 29 store | Schema 27 store | Orbit store | Cold RSS (s29) | Cold RSS (Orbit) |",
    "|---|---:|---:|---:|---:|---:|",
    ...footprintRows,
    "",
    "### Cold CLI symbol queries (median of 5; min, max spread)",
    "",
    "| Symbol (Repo) | DevMap schema 29 | DevMap schema 27 | Orbit | Winner (s29 vs Orbit) |",
    "|---|---:|---:|---:|---|",
    ...queryRows,
  ].join("\n");
}

/**
 * Render the 2026-11-19 Orbit one-file edit instruction-retirement block.
 */
export function renderOrbit20261119Block(run1119, relCompBase = "../../benchmarks/results/competition") {
  assertSameSession([run1119]);
  const rows = [];
  for (const c of run1119.corpora) {
    const mainM = getMetric(run1119, c.name, "edit_instructions", "main");
    const s29M = getMetric(run1119, c.name, "edit_instructions", "s29");
    const orbM = getMetric(run1119, c.name, "edit_instructions", "orbit");
    const mainOverOrbit = (mainM.min / orbM.min).toFixed(1);
    const s29OverOrbit = (s29M.min / orbM.min).toFixed(1);
    rows.push(
      `| ${c.name} | ${formatSpread(mainM, 2)} | ${formatSpread(s29M, 2)} | ${formatSpread(orbM, 2)} | **${mainOverOrbit}×** | ${s29OverOrbit}× |`
    );
  }

  const ratioSummary = summarize1119InstructionRatios(run1119);
  return [
    `Session: \`${run1119.session_id}\` (${run1119.run_date}, ${run1119.host}). Wall times in this session were load-skewed (load1 20–81) and are not comparable to \`20261105-orbit\`; retired instruction counts are load-independent. DevMap \`290e355b\` retired **${ratioSummary.minRatio.toFixed(1)}×–${ratioSummary.maxRatio.toFixed(1)}×** Orbit's instructions on one-file edits across the ${ratioSummary.corpusCount} tested repos. Raw data: ${rawLinksMarkdown(relCompBase, run1119)}.`,
    "",
    "| Repo | DevMap `290e355b` (min / med / max) | DevMap schema 29 (min / med / max) | Orbit (min / med / max) | `290e355b` / Orbit | s29 / Orbit |",
    "|---|---:|---:|---:|---:|---:|",
    ...rows,
  ].join("\n");
}

/**
 * Render the docs/devmap/README.md benchmark comparison block.
 */
export function renderDevmapReadmeBlock(
  runs,
  relCompBase = "../../benchmarks/results/competition",
  { latestLatency = null, latestAccuracy = null } = {}
) {
  const orbit1105 = runs.find((r) => r.run_id === "20261105-orbit");
  const orbit1119 = runs.find((r) => r.run_id === "20261119-orbit");

  const parts = [
    renderComparisonSummaryBlock(runs, relCompBase, { latestAccuracy }),
    "",
    "### Latest noise-gated six-tool latency",
    "",
    renderNoiseGatedLatencyBlock(latestLatency, relCompBase),
    "",
    "### Latest SCIP-verified caller accuracy",
    "",
    renderScipAccuracyBlock(latestAccuracy, relCompBase),
    "",
    "### Latest Orbit session: DevMap 0.2.5 vs Orbit (2026-11-05)",
    "",
    renderOrbit20261105Block(orbit1105, relCompBase),
  ];
  if (orbit1119) {
    parts.push(
      "",
      "### One-file edit instruction retirement (2026-11-19)",
      "",
      renderOrbit20261119Block(orbit1119, relCompBase)
    );
  }
  return parts.join("\n");
}

/**
 * Render the benchmarks/results/competition/README.md index block.
 */
export function renderCompetitionIndexBlock(runs, relCompBase = ".", gatedRuns = []) {
  const orbit1105 = runs.find((r) => r.run_id === "20261105-orbit");
  const orbit1119 = runs.find((r) => r.run_id === "20261119-orbit");
  const v022 = runs.find((r) => r.run_id === "20260914-v0.2.2");

  const tableRows = runs.map((run) => {
    const toolNames = Object.values(run.tools)
      .map((t) => t.label)
      .join(", ");
    const statDesc = `${run.primary_statistic}-of-${run.repeat_count}${run.interleaved ? " interleaved" : ""}`;
    return `| \`${run.run_id}\` | ${run.run_date} | ${run.corpora.length} | ${statDesc} | ${toolNames} | ${rawLinksMarkdown(relCompBase, run)} |`;
  });

  const coldW = orbit1105 ? countWins(orbit1105, "cold", "devmap", "orbit") : null;
  const editW = orbit1105 ? countWins(orbit1105, "edit", "devmap", "orbit") : null;
  const refW = orbit1105 ? countWins(orbit1105, "refresh", "devmap", "orbit") : null;
  const instr = orbit1119 ? summarize1119InstructionRatios(orbit1119) : null;

  const gatedSection = [];
  if (gatedRuns.length > 0) {
    gatedSection.push(
      "",
      "### Gated SCIP accuracy and noise-gated latency runs (auto-indexed from `summary.json`)",
      "",
      "| Run | Date | Mode | Corpora | Measured tools / arms | Artifacts |",
      "|---|---|---|---:|---|---|"
    );
    for (const gr of gatedRuns) {
      const repos = Array.isArray(gr.repositories) ? gr.repositories.length : 0;
      const participants = gr.mode === "accuracy" ? (gr.tools ?? []).join(", ") : (gr.arms ?? []).join(", ");
      const detailFile = gr.mode === "accuracy" ? "accuracy.json" : "latency.json";
      const links = [
        gr.report_path ? `[REPORT.md](${joinLink(relCompBase, gr.run_id, gr.report_path)})` : null,
        `[summary.json](${joinLink(relCompBase, gr.run_id, "summary.json")})`,
        `[${detailFile}](${joinLink(relCompBase, gr.run_id, detailFile)})`,
      ]
        .filter(Boolean)
        .join(" · ");
      const mode = gr.mode === "accuracy" && !hasVerifiedOracle(gr) ? "`accuracy`, withdrawn: oracle not verified" : `\`${gr.mode}\``;
      gatedSection.push(`| \`${gr.run_id}\` | ${gr.run_date} | ${mode} | ${repos} | ${participants} | ${links} |`);
    }
  }

  return [
    "### Structured competition runs (auto-indexed from `summary.json`)",
    "",
    "Each row is a separate benchmark session. **Do not compare cells across sessions or across different corpus sets.**",
    "",
    "| Run | Date | Corpora | Statistic | Tools | Artifacts |",
    "|---|---|---:|---|---|---|",
    ...tableRows,
    ...gatedSection,
    "",
    "### Latest session headlines",
    "",
    orbit1105
      ? `- **${orbit1105.run_date} (\`20261105-orbit\`, DevMap 0.2.5 vs Orbit):** Orbit beat DevMap schema 29 on **${coldW.bWins}/${coldW.total} cold indexes** (${coldW.bFactorRange[0].toFixed(1)}×–${coldW.bFactorRange[1].toFixed(1)}× faster) and **${editW.bWins}/${editW.total} one-file edits** (${editW.bFactorRange[0].toFixed(1)}×–${editW.bFactorRange[1].toFixed(1)}× faster); DevMap led **${refW.aWins}/${refW.total} unchanged refreshes** and \`scholarlm\` cold/edit.`
      : null,
    orbit1119
      ? `- **${orbit1119.run_date} (\`20261119-orbit\`, edit instruction follow-up):** DevMap \`290e355b\` retired **${instr.minRatio.toFixed(1)}×–${instr.maxRatio.toFixed(1)}×** Orbit's instructions on one-file edits across ${instr.corpusCount} repos (load-independent metric).`
      : null,
    v022
      ? `- **${v022.run_date} (\`20260914-v0.2.2\`, six-tool matrix):** DevMap 0.2.2 led cold index and unchanged refresh across 4 corpora against the 4 other standalone CLIs, and lost one-file edit to CodeGraph on all 4 corpora.`
      : null,
  ]
    .filter((line) => line !== null)
    .join("\n");
}

/**
 * Replace the contents inside `<!-- BEGIN GENERATED: <blockId> -->` and
 * `<!-- END GENERATED: <blockId> -->` while preserving leading indentation.
 *
 * @param {string} content
 * @param {string} blockId
 * @param {string} renderedBody
 */
export function replaceGeneratedBlock(content, blockId, renderedBody) {
  const beginMarker = `<!-- BEGIN GENERATED: ${blockId} -->`;
  const endMarker = `<!-- END GENERATED: ${blockId} -->`;

  const beginIdx = content.indexOf(beginMarker);
  if (beginIdx === -1) {
    throw new Error(`Missing start marker "${beginMarker}"`);
  }
  if (content.indexOf(beginMarker, beginIdx + beginMarker.length) !== -1) {
    throw new Error(`Duplicate start marker "${beginMarker}"`);
  }
  const endIdx = content.indexOf(endMarker);
  if (endIdx === -1) {
    throw new Error(`Missing end marker "${endMarker}"`);
  }
  if (content.indexOf(endMarker, endIdx + endMarker.length) !== -1) {
    throw new Error(`Duplicate end marker "${endMarker}"`);
  }
  if (endIdx < beginIdx) {
    throw new Error(`End marker appears before start marker for "${blockId}"`);
  }

  const lineStart = content.lastIndexOf("\n", beginIdx) + 1;
  const indent = content.slice(lineStart, beginIdx);
  const endLineStart = content.lastIndexOf("\n", endIdx) + 1;
  const endIndent = content.slice(endLineStart, endIdx);

  const indentedBody = renderedBody
    .split("\n")
    .map((line) => (line.length > 0 ? `${indent}${line}` : ""))
    .join("\n");

  const before = content.slice(0, beginIdx + beginMarker.length);
  const after = content.slice(endLineStart);
  return `${before}\n${indentedBody}\n${endIndent}${after.slice(endIndent.length)}`;
}

/**
 * Compute all target files and their expected contents for a given repo root.
 * @param {string} [repoRoot]
 */
export function renderAllTargets(repoRoot = REPO_ROOT) {
  const compDir = path.join(repoRoot, "benchmarks", "results", "competition");
  const runs = discoverRuns(compDir);
  const gatedRuns = discoverGatedRuns(compDir);
  const latestAccuracy = gatedRuns.find((r) => r.mode === "accuracy" && hasVerifiedOracle(r)) ?? null;
  const latestLatency = gatedRuns.find((r) => r.mode === "latency") ?? null;
  const orbit1105 = runs.find((r) => r.run_id === "20261105-orbit");
  const orbit1119 = runs.find((r) => r.run_id === "20261119-orbit");
  const v022 = runs.find((r) => r.run_id === "20260914-v0.2.2");

  const targets = [
    {
      relPath: "README.md",
      blocks: [
        {
          id: "benchmark-summary",
          body: renderReadmeSummaryBlock(runs, "benchmarks/results/competition", { latestAccuracy }),
        },
      ],
    },
    {
      relPath: "docs/devmap/comparison.md",
      blocks: [
        {
          id: "devmap-comparison-summary",
          body: renderComparisonSummaryBlock(runs, "../../benchmarks/results/competition", { latestAccuracy }),
        },
        {
          id: "devmap-peer-stages",
          body: renderPeerStagesBlock(runs, "../../benchmarks/results/competition"),
        },
        {
          id: "devmap-v022-indexing",
          body: renderV022IndexingBlock(v022, "../../benchmarks/results/competition"),
        },
        {
          id: "devmap-v022-devcouncil-matrix",
          body: renderV022DevCouncilMatrixBlock(v022, "../../benchmarks/results/competition"),
        },
        {
          id: "devmap-v022-ab-summary",
          body: renderV022AbSummaryBlock(v022, "../../benchmarks/results/competition"),
        },
        {
          id: "devmap-scip-accuracy",
          body: renderScipAccuracyBlock(latestAccuracy, "../../benchmarks/results/competition"),
        },
        {
          id: "devmap-peer-impact",
          body: renderPeerImpactBlock(repoRoot, "../../benchmarks/results/accuracy"),
        },
        {
          id: "devmap-noise-gated-latency",
          body: renderNoiseGatedLatencyBlock(latestLatency, "../../benchmarks/results/competition"),
        },
        {
          id: "devmap-orbit-20261105",
          body: renderOrbit20261105Block(orbit1105, "../../benchmarks/results/competition"),
        },
        ...(orbit1119
          ? [
              {
                id: "devmap-orbit-20261119",
                body: renderOrbit20261119Block(orbit1119, "../../benchmarks/results/competition"),
              },
            ]
          : []),
      ],
    },
    {
      relPath: "docs/devmap/README.md",
      blocks: [
        {
          id: "devmap-readme-benchmarks",
          body: renderDevmapReadmeBlock(runs, "../../benchmarks/results/competition", {
            latestLatency,
            latestAccuracy,
          }),
        },
        {
          id: "devmap-readme-v022-ab",
          body: renderV022HeadlinesBlock(v022, "../../benchmarks/results/competition"),
        },
      ],
    },
    {
      relPath: "benchmarks/results/competition/README.md",
      blocks: [
        {
          id: "competition-index",
          body: renderCompetitionIndexBlock(runs, ".", gatedRuns),
        },
        {
          id: "competition-v022-summary",
          body: renderV022HeadlinesBlock(v022, "."),
        },
      ],
    },
  ];

  return targets.map((t) => {
    const absPath = path.join(repoRoot, t.relPath);
    const original = fs.readFileSync(absPath, "utf8");
    let updated = original;
    for (const block of t.blocks) {
      updated = replaceGeneratedBlock(updated, block.id, block.body);
    }
    return {
      relPath: t.relPath,
      absPath,
      original,
      updated,
      changed: original !== updated,
    };
  });
}

function formatLineDiff(relPath, before, after) {
  const oldLines = before.split("\n");
  const newLines = after.split("\n");
  const maxLen = Math.max(oldLines.length, newLines.length);
  const diffLines = [`--- a/${relPath}`, `+++ b/${relPath}`];
  let shown = 0;
  for (let i = 0; i < maxLen; i += 1) {
    if (oldLines[i] === newLines[i]) continue;
    diffLines.push(`@@ line ${i + 1} @@`);
    if (oldLines[i] !== undefined) diffLines.push(`- ${oldLines[i]}`);
    if (newLines[i] !== undefined) diffLines.push(`+ ${newLines[i]}`);
    shown += 1;
    if (shown >= 30) {
      diffLines.push("... (diff truncated)");
      break;
    }
  }
  return diffLines.join("\n");
}

/**
 * Run generator or drift check.
 * @param {{ check?: boolean, repoRoot?: string }} [options]
 */
export function run({ check = false, repoRoot = REPO_ROOT } = {}) {
  const results = renderAllTargets(repoRoot);
  const drifted = results.filter((r) => r.changed);

  if (check) {
    const violations = results.flatMap((r) => validateComparisonClaims(r.original, r.relPath, { repoRoot }));

    if (drifted.length > 0 || violations.length > 0) {
      const parts = [];
      if (drifted.length > 0) {
        const details = drifted.map((r) => formatLineDiff(r.relPath, r.original, r.updated)).join("\n\n");
        parts.push(
          `Benchmark documentation drifted in ${drifted.length} file(s): ${drifted.map((r) => r.relPath).join(", ")}\n` +
            `Run \`npm run gen:benchmark-docs\` to regenerate.\n\n${details}`
        );
      }
      if (violations.length > 0) {
        const formatted = violations.map((v) => `${v.file}:${v.line}: [${v.rule}] ${v.message}`).join("\n");
        parts.push(`Comparison claim lint failed with ${violations.length} violation(s):\n${formatted}`);
      }
      return {
        ok: false,
        drifted: drifted.map((r) => r.relPath),
        violations,
        message: parts.join("\n\n"),
      };
    }
    return {
      ok: true,
      drifted: [],
      violations: [],
      message: `All ${results.length} benchmark documentation files match committed artifacts.`,
    };
  }

  for (const r of drifted) {
    fs.writeFileSync(r.absPath, r.updated, "utf8");
  }
  return {
    ok: true,
    drifted: drifted.map((r) => r.relPath),
    message:
      drifted.length > 0
        ? `Updated ${drifted.length} benchmark documentation file(s): ${drifted.map((r) => r.relPath).join(", ")}`
        : `All ${results.length} benchmark documentation files are already up to date.`,
  };
}

function main() {
  const args = process.argv.slice(2);
  const check = args.includes("--check");
  const res = run({ check });
  if (!res.ok) {
    console.error(res.message);
    process.exit(1);
  }
  console.log(res.message);
}

if (process.argv[1] && path.resolve(process.argv[1]) === __filename) {
  main();
}
