#!/usr/bin/env node
/**
 * DevMap parity matrix validator and deterministic Markdown renderer.
 *
 * Single source of truth: docs/parity/devmap.json
 * Rendered outputs:       docs/parity/devmap.md
 *                         docs/devmap/comparison.md (devmap-parity-overview block)
 *
 * Modes:
 *   node scripts/check-parity-matrix.mjs          # validate JSON and regenerate outputs
 *   node scripts/check-parity-matrix.mjs --check  # validate JSON and fail if any output drifted
 */

import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { hasVerifiedOracle, loadRunManifest, replaceGeneratedBlock } from "./gen-benchmark-docs.mjs";

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);

export const REPO_ROOT = path.resolve(__dirname, "..");
export const DATA_PATH = path.join(REPO_ROOT, "docs", "parity", "devmap.json");
export const MARKDOWN_PATH = path.join(REPO_ROOT, "docs", "parity", "devmap.md");
export const COMPARISON_PATH = path.join(REPO_ROOT, "docs", "devmap", "comparison.md");
export const PARITY_OVERVIEW_BLOCK_ID = "devmap-parity-overview";

export const SCHEMA_VERSION = 4;
export const DEFAULT_STALENESS_DAYS = 90;
export const VERIFICATION_PATHS = [
  "public_doc",
  "accuracy_harness",
  "competition_bench",
  "not_applicable",
];

export const REQUIRED_INTERNAL_TOOLS = [
  "devmap",
];

export const PEER_GROUPS = [
  "code_intelligence",
  "local_graph",
];

export const PEER_GROUP_LABELS = {
  code_intelligence: "Code Intelligence Peers",
  local_graph: "Local Code-Graph Peers",
};

export const COMPETITOR_PEER_GROUPS = {
  "sourcegraph-scip": "code_intelligence",
  "github-codeql": "code_intelligence",
  "semgrep": "code_intelligence",
  "aider-repo-map": "code_intelligence",
  "serena": "code_intelligence",
  "codegraph": "local_graph",
  "codebase-memory-mcp": "local_graph",
  "graphify": "local_graph",
  "gitnexus": "local_graph",
  "gortex": "local_graph",
};

export const REQUIRED_COMPETITORS = Object.keys(COMPETITOR_PEER_GROUPS);

export const REQUIRED_DIMENSIONS = [
  "languages_covered",
  "symbol_reference_accuracy",
  "impact_affected_test_recall",
  "index_build_incremental_time",
  "query_latency",
  "store_size",
  "mcp_tool_coverage",
  "install_footprint",
  "embeddability",
];

const VALID_CATEGORIES = new Set(["internal", "competitor"]);
const VALID_PEER_GROUPS = new Set(PEER_GROUPS);
const VALID_STATUSES = new Set(["verified", "unverified"]);
const VALID_SOURCE_TYPES = new Set(["public_doc", "reproduced_run"]);
const VALID_VERIFICATION_PATHS = new Set(VERIFICATION_PATHS);
const ISO_DATE_RE = /^(\d{4})-(\d{2})-(\d{2})$/;
const SEMVER_OR_TAG_RE =
  /^(?:[a-z0-9][a-z0-9._-]*-)?v?\d+\.\d+(?:\.\d+)?(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?$/i;
const COMMIT_HASH_RE = /^[0-9a-f]{7,40}$/i;

const MANIFEST_TOOL_ALIASES = {
  "github-codeql": ["codeql"],
  "sourcegraph-scip": ["scip"],
  "codebase-memory-mcp": ["cbm"],
};

/**
 * Validates that a string is a real YYYY-MM-DD calendar date.
 * @param {unknown} value
 * @returns {boolean}
 */
export function isValidIsoDate(value) {
  if (typeof value !== "string") return false;
  const match = ISO_DATE_RE.exec(value);
  if (!match) return false;
  const year = Number(match[1]);
  const month = Number(match[2]);
  const day = Number(match[3]);
  const dt = new Date(Date.UTC(year, month - 1, day));
  return (
    dt.getUTCFullYear() === year &&
    dt.getUTCMonth() === month - 1 &&
    dt.getUTCDate() === day
  );
}

/**
 * Computes whole UTC days elapsed from `fromIsoDate` to `toIsoDate`.
 * Returns null if either argument is not a valid ISO calendar date.
 * @param {string} fromIsoDate
 * @param {string} toIsoDate
 * @returns {number | null}
 */
export function ageInDays(fromIsoDate, toIsoDate) {
  if (!isValidIsoDate(fromIsoDate) || !isValidIsoDate(toIsoDate)) {
    return null;
  }
  const fromMatch = ISO_DATE_RE.exec(fromIsoDate);
  const toMatch = ISO_DATE_RE.exec(toIsoDate);
  const fromMs = Date.UTC(Number(fromMatch[1]), Number(fromMatch[2]) - 1, Number(fromMatch[3]));
  const toMs = Date.UTC(Number(toMatch[1]), Number(toMatch[2]) - 1, Number(toMatch[3]));
  return Math.floor((toMs - fromMs) / 86_400_000);
}

/**
 * Finds verified cells whose verified_date is older than maxAgeDays relative to asOfDate.
 * @param {Record<string, any>} data
 * @param {{ maxAgeDays?: number, asOfDate?: string }} [options]
 * @returns {Array<{
 *   tool_id: string,
 *   tool_name: string,
 *   dimension_id: string,
 *   dimension_name: string,
 *   pinned_version: string,
 *   verified_date: string,
 *   age_days: number,
 *   max_age_days: number,
 *   cell: Record<string, any>,
 * }>}
 */
export function findStaleCells(data, options = {}) {
  const maxAgeDays = options.maxAgeDays ?? DEFAULT_STALENESS_DAYS;
  const asOfDate = options.asOfDate ?? data?.updated_date;
  if (typeof maxAgeDays !== "number" || !Number.isFinite(maxAgeDays) || maxAgeDays < 0) {
    return [];
  }
  if (!isValidIsoDate(asOfDate) || !data || !Array.isArray(data.cells)) {
    return [];
  }

  const toolNames = new Map(
    Array.isArray(data.tools) ? data.tools.map((t) => [t.id, t.name ?? t.id]) : []
  );
  const dimNames = new Map(
    Array.isArray(data.dimensions) ? data.dimensions.map((d) => [d.id, d.name ?? d.id]) : []
  );

  const stale = [];
  for (const cell of data.cells) {
    if (!cell || cell.status !== "verified" || !isValidIsoDate(cell.verified_date)) {
      continue;
    }
    const age = ageInDays(cell.verified_date, asOfDate);
    if (age !== null && age > maxAgeDays) {
      stale.push({
        tool_id: cell.tool_id,
        tool_name: toolNames.get(cell.tool_id) ?? cell.tool_id,
        dimension_id: cell.dimension_id,
        dimension_name: dimNames.get(cell.dimension_id) ?? cell.dimension_id,
        pinned_version: cell.pinned_version ?? "",
        verified_date: cell.verified_date,
        age_days: age,
        max_age_days: maxAgeDays,
        cell,
      });
    }
  }
  return stale;
}

/**
 * Summarizes unverified cells by verification_path.
 * @param {Record<string, any>} data
 * @returns {{ total: number, byPath: Record<string, number> }}
 */
export function computeUnverifiedSummary(data) {
  const byPath = {};
  let total = 0;
  if (!data || !Array.isArray(data.cells)) {
    return { total, byPath };
  }
  for (const cell of data.cells) {
    if (cell && cell.status === "unverified") {
      total++;
      const vp = typeof cell.verification_path === "string" ? cell.verification_path : "unknown";
      byPath[vp] = (byPath[vp] ?? 0) + 1;
    }
  }
  return { total, byPath };
}

/**
 * Validates that a pinned_version is a semantic version, release tag, or
 * 7-to-40-character hexadecimal commit hash (rejecting generic doc labels).
 * @param {unknown} value
 * @returns {boolean}
 */
export function isValidPinnedVersion(value) {
  if (typeof value !== "string") return false;
  if (value.length === 0 || value !== value.trim() || /\s/.test(value)) {
    return false;
  }
  return SEMVER_OR_TAG_RE.test(value) || COMMIT_HASH_RE.test(value);
}

/**
 * Strips a single optional leading "v" from a version token for comparison.
 * @param {string} v
 * @returns {string}
 */
function stripLeadingV(v) {
  return v.replace(/^v(?=\d)/i, "");
}

/**
 * Checks whether a cell's pinned_version matches the tool version recorded in
 * a competition summary.json manifest.
 * @param {string} pinnedVersion
 * @param {string} manifestVersion
 * @returns {boolean}
 */
function matchesManifestVersion(pinnedVersion, manifestVersion) {
  const pinned = pinnedVersion.trim();
  const recorded = manifestVersion.trim();
  if (!pinned || !recorded) return false;

  if (stripLeadingV(pinned) === stripLeadingV(recorded)) {
    return true;
  }

  // Handle verbose CLI version banners such as:
  // "devmap 0.2.5 (store schema 29, code graph schema 2, extract schema 98, build 5a4a15e7a6ff)"
  // or "orbit 0.163.0-38-g3d379c2" or "CodeQL command-line toolchain release 2.27.7."
  // or, for several binaries in one arm, "scip-python 0.6.8, scip-go 0.2.10"
  const bannerVerMatch = /^[a-z0-9._-]+(?:\s+command-line toolchain release)?\s+(v?\d+\.\d+(?:\.\d+)?(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?)[.,]?(?:\s|$)/i.exec(
    recorded
  );
  if (bannerVerMatch && stripLeadingV(pinned) === stripLeadingV(bannerVerMatch[1])) {
    return true;
  }

  const buildHashMatch = /\bbuild\s+([0-9a-f]{7,40})\b/i.exec(recorded);
  if (buildHashMatch && pinned.toLowerCase() === buildHashMatch[1].toLowerCase()) {
    return true;
  }

  return false;
}

/**
 * Validates a clean POSIX repo-relative path (no traversal, no protocol).
 * @param {unknown} value
 * @param {string} fieldName
 * @param {string | null} repoRoot
 * @returns {{ error: string | null, absPath: string | null }}
 */
function validateRepoRelativePath(value, fieldName, repoRoot) {
  if (typeof value !== "string" || value.trim().length === 0) {
    return { error: `missing or empty "${fieldName}"`, absPath: null };
  }
  const trimmed = value.trim();
  if (/^https?:\/\//i.test(trimmed) || trimmed.startsWith("/") || trimmed.includes("\\")) {
    return {
      error: `"${fieldName}" must be a POSIX repo-relative path, got ${JSON.stringify(value)}`,
      absPath: null,
    };
  }
  const filePart = trimmed.split("#")[0];
  if (!filePart) {
    return { error: `"${fieldName}" path is empty before anchor: ${JSON.stringify(value)}`, absPath: null };
  }
  const segments = filePart.split("/");
  if (segments.some((seg) => seg === "" || seg === "." || seg === "..")) {
    return {
      error: `"${fieldName}" must be a clean repo-relative path without traversal segments, got ${JSON.stringify(value)}`,
      absPath: null,
    };
  }
  if (repoRoot) {
    const absPath = path.join(repoRoot, filePart);
    if (!fs.existsSync(absPath)) {
      return { error: `repo-relative "${fieldName}" does not exist: ${filePart}`, absPath: null };
    }
    return { error: null, absPath };
  }
  return { error: null, absPath: null };
}

/**
 * Validates a source reference as either an https:// URL or a safe repo-relative path.
 * @param {unknown} value
 * @param {string | null} repoRoot
 * @returns {string | null} error message or null if valid
 */
function validateSourceRef(value, repoRoot) {
  if (typeof value !== "string" || value.trim().length === 0) {
    return 'missing or empty "source_ref"';
  }
  const trimmed = value.trim();
  if (/^https?:\/\//i.test(trimmed)) {
    let parsed;
    try {
      parsed = new URL(trimmed);
    } catch {
      return `invalid URL in "source_ref": ${JSON.stringify(value)}`;
    }
    if (parsed.protocol !== "https:") {
      return `public "source_ref" URL must use https://, got ${JSON.stringify(value)}`;
    }
    return null;
  }

  return validateRepoRelativePath(trimmed, "source_ref", repoRoot).error;
}

/**
 * Extracts a YYYY-MM-DD date from a directory or run_id prefix (e.g. "20261218-scip-accuracy").
 * @param {string} name
 * @returns {string | null}
 */
function parseDatePrefix(name) {
  const m = /^(\d{4})(\d{2})(\d{2})(?:$|[^0-9])/.exec(name);
  if (!m) return null;
  const iso = `${m[1]}-${m[2]}-${m[3]}`;
  return isValidIsoDate(iso) ? iso : null;
}

/**
 * Extracts a YYYY-MM-DD date from an ISO timestamp string.
 * @param {unknown} value
 * @returns {string | null}
 */
function parseIsoTimestampDate(value) {
  if (typeof value !== "string" || value.length < 10) return null;
  const datePart = value.slice(0, 10);
  return isValidIsoDate(datePart) ? datePart : null;
}

/**
 * Loads a competition, accuracy-harness, or SCIP-accuracy summary.json manifest
 * strictly read-only, supporting canonical v1 manifests, accuracy-harness v1
 * manifests, SCIP-accuracy manifests, and legacy multi-repo runs (e.g. 20260914-v0.2.2).
 *
 * @param {string} absPath
 * @param {Map<string, { manifest?: Record<string, any>, error?: string }>} cache
 * @returns {{ manifest?: Record<string, any>, error?: string }}
 */
function loadManifestReadOnly(absPath, cache) {
  if (cache.has(absPath)) {
    return cache.get(absPath);
  }

  let result;
  try {
    const raw = JSON.parse(fs.readFileSync(absPath, "utf8"));
    if (
      raw &&
      raw.schema_version === 1 &&
      raw.provenance &&
      typeof raw.provenance === "object" &&
      !Array.isArray(raw.provenance) &&
      raw.provenance.binaries &&
      typeof raw.provenance.binaries === "object" &&
      !raw.tools
    ) {
      // Accuracy-harness manifest (e.g. benchmarks/results/accuracy/20261216-multirepo/summary.json)
      const runDate =
        parseIsoTimestampDate(raw.provenance.timestamp_utc) ??
        (typeof raw.run_id === "string" ? parseDatePrefix(raw.run_id) : null) ??
        parseDatePrefix(path.basename(path.dirname(absPath)));
      if (!runDate) {
        result = {
          error: `accuracy-harness manifest has invalid or missing provenance date (timestamp_utc=${JSON.stringify(raw.provenance.timestamp_utc)}, run_id=${JSON.stringify(raw.run_id)})`,
        };
      } else {
        const tools = {};
        for (const [toolId, bin] of Object.entries(raw.provenance.binaries)) {
          if (bin && typeof bin === "object") {
            tools[toolId] = {
              label: toolId,
              sha256: typeof bin.sha256 === "string" ? bin.sha256 : null,
              version: typeof bin.version === "string" ? bin.version : null,
            };
          }
        }
        result = {
          manifest: {
            schema_version: 1,
            format: "accuracy_harness",
            run_id: raw.run_id,
            run_date: runDate,
            tools,
            provenance: raw.provenance,
            blast_radius: raw.blast_radius,
            notes: raw.notes,
            withdrawn: raw.withdrawn,
          },
        };
      }
    } else if (raw && raw.schema_version === 1) {
      if (typeof raw.run_date !== "string" || !isValidIsoDate(raw.run_date)) {
        result = { error: `manifest has invalid or missing "run_date": ${JSON.stringify(raw.run_date)}` };
      } else if (!raw.tools || typeof raw.tools !== "object" || Array.isArray(raw.tools)) {
        result = { error: 'manifest is missing "tools" object' };
      } else {
        result = { manifest: raw };
      }
    } else if (
      raw &&
      raw.mode === "accuracy" &&
      Array.isArray(raw.tools) &&
      raw.cells &&
      typeof raw.cells === "object"
    ) {
      // SCIP-accuracy manifest (e.g. benchmarks/results/competition/20261218-scip-accuracy/summary.json)
      const runDir = path.dirname(absPath);
      const binariesPath = path.join(runDir, "binaries.json");
      let binaries = null;
      if (fs.existsSync(binariesPath)) {
        binaries = JSON.parse(fs.readFileSync(binariesPath, "utf8"));
      }
      let runDate =
        (typeof raw.run_date === "string" && isValidIsoDate(raw.run_date) ? raw.run_date : null) ??
        parseDatePrefix(path.basename(runDir));
      const tools = {};
      for (const toolId of raw.tools) {
        if (typeof toolId !== "string") continue;
        const bin = binaries && typeof binaries === "object" ? binaries[toolId] : null;
        if (!runDate && bin && typeof bin.mtime === "string") {
          runDate = parseIsoTimestampDate(bin.mtime);
        }
        tools[toolId] = {
          label: toolId,
          version: bin && typeof bin.version === "string" ? bin.version : null,
          sha256: bin && typeof bin.sha256 === "string" ? bin.sha256 : null,
        };
      }
      if (!runDate) {
        result = { error: "SCIP-accuracy manifest is missing a resolvable run_date" };
      } else {
        result = {
          manifest: {
            schema_version: 1,
            format: "scip_accuracy",
            mode: raw.mode,
            run_id: raw.run_id,
            run_date: runDate,
            tools,
            cells: raw.cells,
            repositories: raw.repositories,
            oracles: raw.oracles,
            notes: raw.notes,
            withdrawn: raw.withdrawn,
          },
        };
      }
    } else if (raw && typeof raw.summary === "object") {
      const normalized = loadRunManifest(path.dirname(absPath));
      result = { manifest: normalized };
    } else {
      result = { error: "unrecognized summary.json manifest format" };
    }
  } catch (err) {
    result = { error: `failed to read manifest: ${err instanceof Error ? err.message : String(err)}` };
  }

  cache.set(absPath, result);
  return result;
}

/**
 * Finds the recorded tool metadata in a manifest's `tools` object.
 * @param {Record<string, any>} manifest
 * @param {string} toolId
 * @param {string} toolName
 * @returns {Record<string, any> | null}
 */
function findManifestTool(manifest, toolId, toolName) {
  const tools = manifest.tools;
  if (!tools || typeof tools !== "object") return null;
  if (tools[toolId]) return tools[toolId];

  const aliases = MANIFEST_TOOL_ALIASES[toolId] ?? [];
  for (const alias of aliases) {
    if (tools[alias]) return tools[alias];
  }

  const lowerId = toolId.toLowerCase();
  const lowerName = toolName.toLowerCase();
  for (const info of Object.values(tools)) {
    if (info && typeof info === "object" && typeof info.label === "string") {
      const label = info.label.toLowerCase();
      if (label === lowerId || label === lowerName) {
        return info;
      }
    }
  }
  return null;
}

/** Which timed stages back each benchmark dimension of a canonical v1 run. */
const DIMENSION_METRICS = {
  index_build_incremental_time: (m) => ["cold", "refresh", "edit"].includes(m.stage),
  store_size: (m) => typeof m.store_mib === "number",
  query_latency: (m) => ["query_search", "callers", "mcp_search"].includes(m.stage) || (typeof m.symbol === "string" && typeof m.median === "number"),
};

const SHA256_HEX_RE = /^[0-9a-f]{64}$/;
const REL_SUMMARY_REF_RE = /(?:\.\.?\/)?[A-Za-z0-9._/-]+\/summary\.json/g;

/**
 * Checks whether a single blast_radius arm entry records measured recall over at least one case.
 * @param {unknown} entry
 * @returns {boolean}
 */
function isMeasuredBlastRadiusEntry(entry) {
  if (!entry || typeof entry !== "object" || Array.isArray(entry)) return false;
  const e = /** @type {Record<string, any>} */ (entry);
  if (typeof e.cases !== "number" || e.cases <= 0) return false;
  if (typeof e.micro_recall !== "number" && typeof e.macro_recall !== "number") return false;
  if (typeof e.unavailable_count === "number" && e.unavailable_count >= e.cases) return false;
  return true;
}

/**
 * Returns candidate blast_radius arm keys for a manifest tool key.
 * @param {string} toolKey
 * @returns {string[]}
 */
function blastRadiusArmKeys(toolKey) {
  const norm = toolKey.replace(/-/g, "_");
  if (toolKey === "devmap") {
    return ["devmap_impact", "devmap_impact_all", "devmap_blast", "devmap_blast_at"];
  }
  const keys = [`peer_${norm}`, norm, toolKey];
  if (toolKey === "cbm") {
    keys.push("peer_codebase_memory_mcp");
  }
  return [...new Set(keys)];
}

/**
 * Checks whether a blast_radius container (`overall` or a `by_repo[repo]` map) has measured
 * results for the given tool key.
 * @param {unknown} container
 * @param {string} toolKey
 * @returns {boolean}
 */
function hasMeasuredBlastRadius(container, toolKey) {
  if (!container || typeof container !== "object" || Array.isArray(container)) return false;
  const map = /** @type {Record<string, unknown>} */ (container);
  for (const key of blastRadiusArmKeys(toolKey)) {
    if (isMeasuredBlastRadiusEntry(map[key])) return true;
  }
  return false;
}

/**
 * Checks whether an oracle entry list for a repository has valid 64-hex SHA-256 indexer digests.
 * @param {unknown} indexers
 * @returns {boolean}
 */
function hasVerifiedOracleIndexers(indexers) {
  return (
    Array.isArray(indexers) &&
    indexers.length > 0 &&
    indexers.every((i) => SHA256_HEX_RE.test(i?.sha256 ?? ""))
  );
}

/**
 * Returns a descriptive reason if a manifest represents or delegates to a withdrawn run,
 * or null if the run is not withdrawn.
 *
 * @param {Record<string, any>} manifest
 * @param {string | null | undefined} manifestPath
 * @param {Map<string, { manifest?: Record<string, any>, error?: string }>} [manifestCache]
 * @param {Set<string>} [visited]
 * @returns {string | null}
 */
function findWithdrawnReason(manifest, manifestPath, manifestCache, visited = new Set()) {
  if (manifestPath) {
    const resolvedSelf = path.resolve(manifestPath);
    if (visited.has(resolvedSelf)) return null;
    visited.add(resolvedSelf);
  }

  if (manifest.withdrawn) {
    return typeof manifest.withdrawn === "string" && manifest.withdrawn.trim().length > 0
      ? `is a withdrawn run (${manifest.withdrawn.trim()})`
      : "is a withdrawn run";
  }

  if (manifest.format === "scip_accuracy" || manifest.mode === "accuracy") {
    if (!hasVerifiedOracle(manifest)) {
      const repos = Array.isArray(manifest.repositories) ? manifest.repositories : [];
      const badRepo = repos.find((repo) => !hasVerifiedOracleIndexers(manifest.oracles?.[repo]));
      return badRepo
        ? `is a withdrawn SCIP-accuracy run: records no verified indexer digest for the ${badRepo} oracle`
        : "is a withdrawn SCIP-accuracy run: records no verified oracle indexer digests";
    }
  }

  const notes = Array.isArray(manifest.notes) ? manifest.notes.filter((n) => typeof n === "string") : [];
  if (notes.some((n) => /\bwithdrawn\b/i.test(n))) {
    return "is marked as a withdrawn run in manifest notes";
  }

  if (manifestPath) {
    const textSources = [
      ...notes,
      ...(Array.isArray(manifest.raw_paths) ? manifest.raw_paths.filter((p) => typeof p === "string") : []),
    ];
    const cache = manifestCache ?? new Map();
    const manifestDir = path.dirname(manifestPath);
    for (const text of textSources) {
      for (const match of text.matchAll(REL_SUMMARY_REF_RE)) {
        const relRef = match[0];
        const refAbs = path.resolve(manifestDir, relRef);
        if (refAbs === path.resolve(manifestPath) || !fs.existsSync(refAbs)) {
          continue;
        }
        const loadedRef = loadManifestReadOnly(refAbs, cache);
        if (loadedRef.manifest) {
          const delegatedReason = findWithdrawnReason(loadedRef.manifest, refAbs, cache, visited);
          if (delegatedReason) {
            return `delegates to withdrawn run ${relRef} (${delegatedReason})`;
          }
        }
      }
    }
  }

  return null;
}

/**
 * Explains why a run does not back a cell, or returns null when it does.
 * Naming a tool in a manifest is not a result: a run lists the tools it failed to measure too.
 *
 * @param {Record<string, any>} manifest
 * @param {string} toolKey key of the tool in manifest.tools
 * @param {string} dimensionId
 * @param {string | null} [manifestPath]
 * @param {Map<string, { manifest?: Record<string, any>, error?: string }>} [manifestCache]
 * @returns {string | null}
 */
function missingEvidence(manifest, toolKey, dimensionId, manifestPath = null, manifestCache = undefined) {
  const withdrawn = findWithdrawnReason(manifest, manifestPath, manifestCache);
  if (withdrawn) {
    return withdrawn;
  }

  if (dimensionId === "symbol_reference_accuracy") {
    if (manifest.format !== "scip_accuracy") return "is not an accuracy run";
    const measured = Object.entries(manifest.cells).filter(
      ([key, cell]) => key.split("/")[1] === toolKey && typeof cell?.f1 === "number"
    );
    if (measured.length === 0) return "has no measured accuracy for this tool";
    for (const repo of new Set(measured.map(([key]) => key.split("/")[0]))) {
      if (!hasVerifiedOracleIndexers(manifest.oracles?.[repo])) {
        return `records no indexer digest for the ${repo} oracle`;
      }
    }
    return null;
  }

  if (dimensionId === "impact_affected_test_recall") {
    const blast = manifest.blast_radius;
    if (!blast || typeof blast !== "object" || Array.isArray(blast)) {
      return "has no blast_radius results";
    }
    if (hasMeasuredBlastRadius(blast.overall, toolKey)) {
      return null;
    }
    if (blast.by_repo && typeof blast.by_repo === "object" && !Array.isArray(blast.by_repo)) {
      for (const repoResults of Object.values(blast.by_repo)) {
        if (hasMeasuredBlastRadius(repoResults, toolKey)) {
          return null;
        }
      }
    }
    return "has no measured blast_radius result for this tool";
  }

  if (dimensionId === "languages_covered") {
    const provenanceRepos = Array.isArray(manifest.provenance?.repositories)
      ? manifest.provenance.repositories
      : null;
    if (provenanceRepos) {
      const blast = manifest.blast_radius;
      const byRepo =
        blast?.by_repo && typeof blast.by_repo === "object" && !Array.isArray(blast.by_repo)
          ? blast.by_repo
          : null;
      const measuredLanguages = new Set();
      if (byRepo) {
        for (const repo of provenanceRepos) {
          if (
            repo &&
            typeof repo.name === "string" &&
            typeof repo.language === "string" &&
            repo.language.trim().length > 0 &&
            hasMeasuredBlastRadius(byRepo[repo.name], toolKey)
          ) {
            measuredLanguages.add(repo.language.trim().toLowerCase());
          }
        }
      } else if (hasMeasuredBlastRadius(blast?.overall, toolKey)) {
        for (const repo of provenanceRepos) {
          if (repo && typeof repo.language === "string" && repo.language.trim().length > 0) {
            measuredLanguages.add(repo.language.trim().toLowerCase());
          }
        }
      }
      if (measuredLanguages.size === 0) {
        return "has no measured multi-language results for this tool";
      }
      if (measuredLanguages.size < 2) {
        return `records measured results for only ${measuredLanguages.size} language for this tool (requires multiple languages)`;
      }
      return null;
    }

    if (manifest.format === "scip_accuracy") {
      const measured = Object.entries(manifest.cells ?? {}).filter(
        ([key, cell]) => key.split("/")[1] === toolKey && typeof cell?.f1 === "number"
      );
      if (measured.length === 0) {
        return "has no measured multi-language accuracy results for this tool";
      }
      const measuredRepos = new Set(measured.map(([key]) => key.split("/")[0]));
      const oracleIndexers = new Set();
      for (const repo of measuredRepos) {
        const indexers = manifest.oracles?.[repo];
        if (!hasVerifiedOracleIndexers(indexers)) {
          return `records no indexer digest for the ${repo} oracle`;
        }
        for (const indexer of indexers) {
          if (typeof indexer?.name === "string" && indexer.name.trim().length > 0) {
            oracleIndexers.add(indexer.name.trim().toLowerCase());
          }
        }
      }
      if (measuredRepos.size < 2 || oracleIndexers.size < 2) {
        return "records measured SCIP-verified results for fewer than 2 languages for this tool";
      }
      return null;
    }

    return "does not record multi-language coverage evidence (expected accuracy-harness provenance.repositories or SHA-256 verified SCIP-accuracy oracles)";
  }

  const backs = DIMENSION_METRICS[dimensionId];
  if (!backs) return null;
  const rows = [...(manifest.metrics ?? []), ...(manifest.queries ?? [])];
  return rows.some((m) => m.tool === toolKey && backs(m)) ? null : "has no measured result for this tool";
}

/**
 * Validates the parsed devmap.json structure and all cell invariants.
 *
 * @param {unknown} data
 * @param {{ repoRoot?: string | null, maxAgeDays?: number, asOfDate?: string, failOnStale?: boolean }} [options]
 * @returns {string[]} list of validation error messages (empty when valid)
 */
export function validateParityMatrix(data, options = {}) {
  const repoRoot = options.repoRoot === undefined ? REPO_ROOT : options.repoRoot;
  const maxAgeDays = options.maxAgeDays ?? DEFAULT_STALENESS_DAYS;
  const failOnStale = Boolean(options.failOnStale);
  const errors = [];

  if (typeof maxAgeDays !== "number" || !Number.isFinite(maxAgeDays) || maxAgeDays < 0) {
    errors.push(`options: "maxAgeDays" must be a non-negative finite number, got ${JSON.stringify(maxAgeDays)}`);
  }
  if (options.asOfDate !== undefined && !isValidIsoDate(options.asOfDate)) {
    errors.push(`options: "asOfDate" must be a valid YYYY-MM-DD date, got ${JSON.stringify(options.asOfDate)}`);
  }

  if (typeof data !== "object" || data === null || Array.isArray(data)) {
    return ["root document must be a JSON object"];
  }

  const doc = /** @type {Record<string, unknown>} */ (data);

  if (doc.schema_version !== SCHEMA_VERSION) {
    errors.push(`root: expected "schema_version" to be ${SCHEMA_VERSION}, got ${JSON.stringify(doc.schema_version)}`);
  }
  if (!isValidIsoDate(doc.updated_date)) {
    errors.push(`root: "updated_date" must be a valid YYYY-MM-DD date, got ${JSON.stringify(doc.updated_date)}`);
  }

  // Validate tools
  const toolMap = new Map();
  if (!Array.isArray(doc.tools) || doc.tools.length === 0) {
    errors.push('root: "tools" must be a non-empty array');
  } else {
    for (let i = 0; i < doc.tools.length; i++) {
      const tool = doc.tools[i];
      if (typeof tool !== "object" || tool === null || Array.isArray(tool)) {
        errors.push(`tools[${i}]: expected object`);
        continue;
      }
      const { id, name, category, peer_group } = /** @type {Record<string, unknown>} */ (tool);
      if (typeof id !== "string" || id.trim().length === 0) {
        errors.push(`tools[${i}]: missing or empty "id"`);
        continue;
      }
      if (toolMap.has(id)) {
        errors.push(`tools[${i}]: duplicate tool id "${id}"`);
        continue;
      }
      if (typeof name !== "string" || name.trim().length === 0) {
        errors.push(`tools[${i}] (${id}): missing or empty "name"`);
      }
      if (typeof category !== "string" || !VALID_CATEGORIES.has(category)) {
        errors.push(
          `tools[${i}] (${id}): "category" must be one of ${[...VALID_CATEGORIES].join(", ")}, got ${JSON.stringify(category)}`
        );
      }
      if (category === "competitor") {
        if (typeof peer_group !== "string" || !VALID_PEER_GROUPS.has(peer_group)) {
          errors.push(
            `tools[${i}] (${id}): competitor "peer_group" must be one of ${PEER_GROUPS.join(", ")}, got ${JSON.stringify(peer_group)}`
          );
        } else if (COMPETITOR_PEER_GROUPS[id] && COMPETITOR_PEER_GROUPS[id] !== peer_group) {
          errors.push(
            `tools[${i}] (${id}): expected "peer_group" to be ${JSON.stringify(COMPETITOR_PEER_GROUPS[id])}, got ${JSON.stringify(peer_group)}`
          );
        }
      } else if (peer_group !== undefined && peer_group !== "internal") {
        errors.push(
          `tools[${i}] (${id}): internal tool "peer_group" must be omitted or "internal", got ${JSON.stringify(peer_group)}`
        );
      }
      toolMap.set(id, {
        id,
        name: typeof name === "string" ? name : id,
        category,
        peer_group: typeof peer_group === "string" ? peer_group : undefined,
      });
    }
  }

  const allowedToolIds = new Set([...REQUIRED_INTERNAL_TOOLS, ...REQUIRED_COMPETITORS]);
  for (const id of toolMap.keys()) {
    if (!allowedToolIds.has(id)) {
      errors.push(`tools (${id}): unexpected out-of-scope tool id`);
    }
  }

  for (const requiredId of REQUIRED_INTERNAL_TOOLS) {
    const entry = toolMap.get(requiredId);
    if (!entry) {
      errors.push(`tools: missing required internal tool "${requiredId}"`);
    } else if (entry.category !== "internal") {
      errors.push(`tools (${requiredId}): expected category "internal", got ${JSON.stringify(entry.category)}`);
    }
  }

  for (const competitorId of REQUIRED_COMPETITORS) {
    const entry = toolMap.get(competitorId);
    if (!entry) {
      errors.push(`tools: missing required competitor "${competitorId}"`);
    } else if (entry.category !== "competitor") {
      errors.push(`tools (${competitorId}): expected category "competitor", got ${JSON.stringify(entry.category)}`);
    }
  }

  // Validate dimensions
  const dimMap = new Map();
  if (!Array.isArray(doc.dimensions) || doc.dimensions.length === 0) {
    errors.push('root: "dimensions" must be a non-empty array');
  } else {
    for (let i = 0; i < doc.dimensions.length; i++) {
      const dim = doc.dimensions[i];
      if (typeof dim !== "object" || dim === null || Array.isArray(dim)) {
        errors.push(`dimensions[${i}]: expected object`);
        continue;
      }
      const { id, name } = /** @type {Record<string, unknown>} */ (dim);
      if (typeof id !== "string" || id.trim().length === 0) {
        errors.push(`dimensions[${i}]: missing or empty "id"`);
        continue;
      }
      if (dimMap.has(id)) {
        errors.push(`dimensions[${i}]: duplicate dimension id "${id}"`);
        continue;
      }
      if (typeof name !== "string" || name.trim().length === 0) {
        errors.push(`dimensions[${i}] (${id}): missing or empty "name"`);
      }
      dimMap.set(id, { id, name: typeof name === "string" ? name : id });
    }
  }

  const allowedDimIds = new Set(REQUIRED_DIMENSIONS);
  for (const id of dimMap.keys()) {
    if (!allowedDimIds.has(id)) {
      errors.push(`dimensions (${id}): unexpected out-of-scope dimension id`);
    }
  }

  for (const requiredDim of REQUIRED_DIMENSIONS) {
    if (!dimMap.has(requiredDim)) {
      errors.push(`dimensions: missing required dimension "${requiredDim}"`);
    }
  }

  // Validate cells
  const seenCells = new Map();
  const manifestCache = new Map();
  if (!Array.isArray(doc.cells)) {
    errors.push('root: "cells" must be an array');
  } else {
    for (let i = 0; i < doc.cells.length; i++) {
      const cell = doc.cells[i];
      if (typeof cell !== "object" || cell === null || Array.isArray(cell)) {
        errors.push(`cells[${i}]: expected object`);
        continue;
      }
      const c = /** @type {Record<string, unknown>} */ (cell);
      const toolId = typeof c.tool_id === "string" ? c.tool_id : "";
      const dimId = typeof c.dimension_id === "string" ? c.dimension_id : "";
      const toolLabel = toolMap.get(toolId)?.name ?? (toolId || `cells[${i}]`);
      const dimLabel = dimMap.get(dimId)?.name ?? (dimId || "<missing dimension>");
      const prefix = `cell [${toolLabel} (${toolId || "?"}) × ${dimLabel} (${dimId || "?"})]`;

      if (!toolId || !toolMap.has(toolId)) {
        errors.push(`${prefix}: unknown or missing "tool_id"`);
      }
      if (!dimId || !dimMap.has(dimId)) {
        errors.push(`${prefix}: unknown or missing "dimension_id"`);
      }

      if (toolId && dimId) {
        const key = `${toolId}::${dimId}`;
        if (seenCells.has(key)) {
          errors.push(`${prefix}: duplicate cell entry`);
        } else {
          seenCells.set(key, c);
        }
      }

      if (typeof c.status !== "string" || !VALID_STATUSES.has(c.status)) {
        errors.push(
          `${prefix}: "status" must be "verified" or "unverified", got ${JSON.stringify(c.status)}`
        );
        continue;
      }

      if (c.status !== "verified") {
        if (c.manifest_ref !== undefined) {
          errors.push(`${prefix}: unverified cell must not declare "manifest_ref"`);
        }
        if (typeof c.verification_path !== "string" || !VALID_VERIFICATION_PATHS.has(c.verification_path)) {
          errors.push(
            `${prefix}: unverified cell is missing or has invalid "verification_path" (expected one of ${VERIFICATION_PATHS.join(", ")}, got ${JSON.stringify(c.verification_path)})`
          );
        }
        if (typeof c.blocker_reason !== "string" || c.blocker_reason.trim().length === 0) {
          errors.push(`${prefix}: unverified cell is missing required non-empty "blocker_reason"`);
        }
        continue;
      }

      if (typeof c.summary !== "string" || c.summary.trim().length === 0) {
        errors.push(`${prefix}: verified cell is missing required non-empty "summary"`);
      }
      if (typeof c.pinned_version !== "string" || c.pinned_version.trim().length === 0) {
        errors.push(`${prefix}: verified cell is missing required non-empty "pinned_version"`);
      } else if (!isValidPinnedVersion(c.pinned_version)) {
        errors.push(
          `${prefix}: verified cell has invalid "pinned_version" ${JSON.stringify(c.pinned_version)} (expected semantic version, release tag, or 7-40 char hex commit hash)`
        );
      }
      if (!isValidIsoDate(c.verified_date)) {
        errors.push(
          `${prefix}: verified cell is missing or has invalid "verified_date" (expected YYYY-MM-DD, got ${JSON.stringify(c.verified_date)})`
        );
      }
      if (typeof c.source_type !== "string" || !VALID_SOURCE_TYPES.has(c.source_type)) {
        errors.push(
          `${prefix}: verified cell has invalid "source_type" (expected "public_doc" or "reproduced_run", got ${JSON.stringify(c.source_type)})`
        );
      }
      const sourceErr = validateSourceRef(c.source_ref, repoRoot);
      if (sourceErr) {
        errors.push(`${prefix}: verified cell has ${sourceErr}`);
      }

      if (c.source_type === "reproduced_run" && c.manifest_ref === undefined) {
        errors.push(`${prefix}: verified "reproduced_run" cell is missing required "manifest_ref"`);
      } else if (c.manifest_ref !== undefined) {
        if (c.source_type !== "reproduced_run") {
          errors.push(`${prefix}: "manifest_ref" is only allowed when "source_type" is "reproduced_run"`);
        } else {
          const { error: manifestPathErr, absPath } = validateRepoRelativePath(
            c.manifest_ref,
            "manifest_ref",
            repoRoot
          );
          if (manifestPathErr) {
            errors.push(`${prefix}: verified cell has ${manifestPathErr}`);
          } else if (absPath) {
            const loaded = loadManifestReadOnly(absPath, manifestCache);
            if (loaded.error) {
              errors.push(`${prefix}: invalid "manifest_ref" (${c.manifest_ref}): ${loaded.error}`);
            } else if (loaded.manifest) {
              const manifest = loaded.manifest;
              if (isValidIsoDate(c.verified_date) && c.verified_date !== manifest.run_date) {
                errors.push(
                  `${prefix}: "verified_date" (${c.verified_date}) does not match manifest run_date (${manifest.run_date}) in ${c.manifest_ref}`
                );
              }
              const toolInfo = findManifestTool(manifest, toolId, toolLabel);
              const hasVersion = toolInfo && typeof toolInfo.version === "string" && toolInfo.version.trim().length > 0;
              const hasSha256 = toolInfo && typeof toolInfo.sha256 === "string" && toolInfo.sha256.trim().length > 0;
              if (!toolInfo || (!hasVersion && !(manifest.format === "accuracy_harness" && hasSha256))) {
                errors.push(
                  `${prefix}: tool "${toolId}" not found with a version in manifest ${c.manifest_ref}`
                );
              } else if (
                hasVersion &&
                typeof c.pinned_version === "string" &&
                isValidPinnedVersion(c.pinned_version) &&
                !matchesManifestVersion(c.pinned_version, toolInfo.version)
              ) {
                errors.push(
                  `${prefix}: "pinned_version" (${c.pinned_version}) does not match manifest tool version (${toolInfo.version}) in ${c.manifest_ref}`
                );
              }
              const toolKey = Object.keys(manifest.tools).find((key) => manifest.tools[key] === toolInfo);
              const gap = toolKey === undefined ? null : missingEvidence(manifest, toolKey, dimId, absPath, manifestCache);
              if (gap) {
                errors.push(`${prefix}: ${c.manifest_ref} ${gap}`);
              }
            }
          }
        }
      }
    }
  }

  // Verify complete matrix coverage (90 competitor cells, 99 total cells)
  let competitorCellCount = 0;
  let totalCellCount = 0;
  for (const [toolId, tool] of toolMap.entries()) {
    for (const [dimId, dim] of dimMap.entries()) {
      const key = `${toolId}::${dimId}`;
      if (!seenCells.has(key)) {
        errors.push(`missing cell for ${tool.name} (${toolId}) × ${dim.name} (${dimId})`);
      } else {
        totalCellCount++;
        if (REQUIRED_COMPETITORS.includes(toolId) && REQUIRED_DIMENSIONS.includes(dimId)) {
          competitorCellCount++;
        }
      }
    }
  }

  const expectedCompetitorCells = REQUIRED_COMPETITORS.length * REQUIRED_DIMENSIONS.length;
  const expectedTotalCells =
    (REQUIRED_INTERNAL_TOOLS.length + REQUIRED_COMPETITORS.length) * REQUIRED_DIMENSIONS.length;
  if (errors.length === 0 && competitorCellCount !== expectedCompetitorCells) {
    errors.push(
      `expected ${expectedCompetitorCells} competitor cells (${REQUIRED_COMPETITORS.length} competitors × ${REQUIRED_DIMENSIONS.length} dimensions), found ${competitorCellCount}`
    );
  }
  if (errors.length === 0 && totalCellCount !== expectedTotalCells) {
    errors.push(`expected ${expectedTotalCells} total cells, found ${totalCellCount}`);
  }

  if (failOnStale) {
    const asOfDate = options.asOfDate ?? (typeof doc.updated_date === "string" ? doc.updated_date : undefined);
    const staleCells = findStaleCells(doc, { maxAgeDays, asOfDate });
    for (const s of staleCells) {
      errors.push(
        `cell [${s.tool_name} (${s.tool_id}) × ${s.dimension_name} (${s.dimension_id})]: stale "verified_date" ${s.verified_date} (${s.age_days} days old > ${s.max_age_days}-day limit as of ${asOfDate})`
      );
    }
  }

  return errors;
}

/**
 * Escapes Markdown table cell text so pipes and newlines cannot break table layout.
 * @param {string} text
 * @returns {string}
 */
export function escapeCell(text) {
  return String(text)
    .replace(/\r?\n/g, " ")
    .replace(/\\/g, "\\\\")
    .replace(/\|/g, "\\|")
    .trim();
}

/**
 * Formats a source_ref for linking from docs/parity/devmap.md.
 * @param {string} sourceRef
 * @returns {{ label: string, href: string }}
 */
function formatSourceLink(sourceRef) {
  if (/^https?:\/\//i.test(sourceRef)) {
    return { label: sourceRef, href: sourceRef };
  }
  const [filePart, anchor] = sourceRef.split("#");
  const rel = path.posix.relative("docs/parity", filePart);
  const href = anchor ? `${rel}#${anchor}` : rel;
  return { label: sourceRef, href };
}

/**
 * Computes coverage counters for a validated parity matrix.
 * @param {Record<string, any>} data
 */
function computeCoverageStats(data) {
  const competitorSet = new Set(REQUIRED_COMPETITORS);
  let totalVerified = 0;
  let competitorVerified = 0;
  let competitorTotal = 0;

  for (const cell of data.cells) {
    if (cell.status === "verified") totalVerified++;
    if (competitorSet.has(cell.tool_id) && REQUIRED_DIMENSIONS.includes(cell.dimension_id)) {
      competitorTotal++;
      if (cell.status === "verified") competitorVerified++;
    }
  }

  return {
    totalVerified,
    totalCells: data.cells.length,
    competitorVerified,
    competitorTotal,
  };
}

/**
 * Renders one peer-group parity table (including DevMap as the first tool column).
 * @param {Array<Record<string, any>>} tools
 * @param {Array<Record<string, any>>} dimensions
 * @param {Map<string, Record<string, any>>} cellLookup
 * @param {Set<string>} staleKeySet
 * @returns {string[]}
 */
function renderGroupTable(tools, dimensions, cellLookup, staleKeySet) {
  const lines = [];
  const headerCells = ["Dimension", ...tools.map((t) => escapeCell(t.name))];
  lines.push(`| ${headerCells.join(" | ")} |`);
  lines.push(`| ${headerCells.map(() => "---").join(" | ")} |`);

  for (const dim of dimensions) {
    const row = [`**${escapeCell(dim.name)}**`];
    for (const tool of tools) {
      const key = `${tool.id}::${dim.id}`;
      const cell = cellLookup.get(key);
      if (!cell || cell.status !== "verified") {
        const vp = cell && typeof cell.verification_path === "string" ? ` (\`${escapeCell(cell.verification_path)}\`)` : "";
        row.push(`\`unverified\`${vp}`);
      } else {
        const { href } = formatSourceLink(cell.source_ref);
        const summary = escapeCell(cell.summary);
        const version = escapeCell(cell.pinned_version);
        const staleTag = staleKeySet.has(key) ? " *(stale)*" : "";
        row.push(`${summary} ([${version}, ${cell.verified_date}](${href}))${staleTag}`);
      }
    }
    lines.push(`| ${row.join(" | ")} |`);
  }
  return lines;
}

/**
 * Formats an unverified path breakdown string (e.g. "10 `accuracy_harness`, 21 `competition_bench`").
 * @param {Record<string, number>} byPath
 * @returns {string}
 */
function formatUnverifiedBreakdown(byPath) {
  const parts = [];
  for (const vp of VERIFICATION_PATHS) {
    if (byPath[vp]) {
      parts.push(`${byPath[vp]} \`${vp}\``);
    }
  }
  for (const [vp, count] of Object.entries(byPath)) {
    if (!VALID_VERIFICATION_PATHS.has(vp) && count > 0) {
      parts.push(`${count} \`${vp}\``);
    }
  }
  return parts.length > 0 ? parts.join(", ") : "none";
}

/**
 * Deterministically renders docs/parity/devmap.md from a validated devmap.json object.
 *
 * @param {Record<string, any>} data
 * @param {{ maxAgeDays?: number, asOfDate?: string }} [options]
 * @returns {string}
 */
export function renderParityMatrixMarkdown(data, options = {}) {
  const maxAgeDays = options.maxAgeDays ?? DEFAULT_STALENESS_DAYS;
  const asOfDate = options.asOfDate ?? data.updated_date;
  const cellLookup = new Map();
  for (const cell of data.cells) {
    cellLookup.set(`${cell.tool_id}::${cell.dimension_id}`, cell);
  }

  const { totalVerified, totalCells, competitorVerified, competitorTotal } = computeCoverageStats(data);
  const staleCells = findStaleCells(data, { maxAgeDays, asOfDate });
  const staleKeySet = new Set(staleCells.map((s) => `${s.tool_id}::${s.dimension_id}`));
  const unverifiedSummary = computeUnverifiedSummary(data);
  const internalTools = data.tools.filter((t) => t.category === "internal");
  const dimCount = data.dimensions.length;

  const lines = [
    "<!-- Generated by scripts/check-parity-matrix.mjs from docs/parity/devmap.json. DO NOT EDIT DIRECTLY. -->",
    "",
    "# DevMap Parity Matrix",
    "",
    `Versioned, source-cited capability parity matrix comparing **DevMap** against ${REQUIRED_COMPETITORS.length} peers (5 code-intelligence tools and 5 local code-graph tools) across ${dimCount} capability dimensions. PR review parity is tracked separately in [\`docs/parity/pr-review.md\`](pr-review.md).`,
    "",
    "- **Source data:** [`docs/parity/devmap.json`](devmap.json)",
    `- **Last updated:** ${data.updated_date}`,
    `- **Coverage:** ${totalVerified}/${totalCells} total cells verified · ${competitorVerified}/${competitorTotal} competitor cells verified`,
    `- **Unverified breakdown:** ${unverifiedSummary.total} unverified (${formatUnverifiedBreakdown(unverifiedSummary.byPath)})`,
    `- **Staleness policy:** ${maxAgeDays} days (as of ${asOfDate}: ${staleCells.length} stale cell${staleCells.length === 1 ? "" : "s"})`,
    "- **Regenerate:** `npm run gen:parity-matrix`",
    "- **Validate in CI:** `npm run check:parity-matrix`",
    "",
    "Every cell without a pinned version, ISO verification date (`YYYY-MM-DD`), and dated public source or reproduced benchmark run is explicitly marked `unverified` with a tracked `verification_path` and `blocker_reason`.",
    "",
    "## Parity Matrix",
  ];

  for (const group of PEER_GROUPS) {
    const groupPeers = data.tools.filter((t) => t.category === "competitor" && t.peer_group === group);
    lines.push("");
    lines.push(`### ${PEER_GROUP_LABELS[group]}`);
    lines.push("");
    lines.push(...renderGroupTable([...internalTools, ...groupPeers], data.dimensions, cellLookup, staleKeySet));
  }

  if (staleCells.length > 0) {
    lines.push("");
    lines.push("## Stale Cells");
    lines.push("");
    lines.push(
      `The following ${staleCells.length} verified cell${staleCells.length === 1 ? "" : "s"} exceed the ${maxAgeDays}-day staleness threshold as of \`${asOfDate}\` and should be re-verified:`
    );
    lines.push("");
    lines.push("| Tool | Dimension | Pinned version | Verified date | Age (days) |");
    lines.push("| --- | --- | --- | --- | ---: |");
    for (const s of staleCells) {
      lines.push(
        `| ${escapeCell(s.tool_name)} | ${escapeCell(s.dimension_name)} | \`${escapeCell(s.pinned_version)}\` | ${s.verified_date} | ${s.age_days} |`
      );
    }
  }

  const unverifiedCells = [];
  for (const tool of data.tools) {
    for (const dim of data.dimensions) {
      const cell = cellLookup.get(`${tool.id}::${dim.id}`);
      if (cell && cell.status === "unverified") {
        unverifiedCells.push({ tool, dim, cell });
      }
    }
  }

  lines.push("");
  lines.push("## Unverified Cells");
  lines.push("");
  if (unverifiedCells.length === 0) {
    lines.push("All parity cells are verified.");
  } else {
    lines.push("| Tool | Dimension | Verification path | Blocker reason |");
    lines.push("| --- | --- | --- | --- |");
    for (const { tool, dim, cell } of unverifiedCells) {
      lines.push(
        `| ${escapeCell(tool.name)} | ${escapeCell(dim.name)} | \`${escapeCell(cell.verification_path)}\` | ${escapeCell(cell.blocker_reason)} |`
      );
    }
  }

  lines.push("");
  lines.push("## Verified Citations");
  lines.push("");

  const verifiedCells = [];
  for (const tool of data.tools) {
    for (const dim of data.dimensions) {
      const cell = cellLookup.get(`${tool.id}::${dim.id}`);
      if (cell && cell.status === "verified") {
        verifiedCells.push({ tool, dim, cell });
      }
    }
  }

  if (verifiedCells.length === 0) {
    lines.push("No verified cells recorded yet.");
  } else {
    lines.push("| Tool | Dimension | Pinned version | Verified date | Source type | Source |");
    lines.push("| --- | --- | --- | --- | --- | --- |");
    for (const { tool, dim, cell } of verifiedCells) {
      const { label, href } = formatSourceLink(cell.source_ref);
      const staleNote = staleKeySet.has(`${tool.id}::${dim.id}`) ? " *(stale)*" : "";
      lines.push(
        `| ${escapeCell(tool.name)} | ${escapeCell(dim.name)} | \`${escapeCell(cell.pinned_version)}\` | ${cell.verified_date}${staleNote} | \`${cell.source_type}\` | [${escapeCell(label)}](${href}) |`
      );
    }
  }

  lines.push("");
  lines.push("## Updating This Matrix");
  lines.push("");
  lines.push(
    '1. Edit `docs/parity/devmap.json` and update the target cell with `status: "verified"`, `summary`, `pinned_version` (semver, release tag, or 7–40 char hex commit hash), `verified_date` (`YYYY-MM-DD`), `source_type` (`public_doc` or `reproduced_run`), `source_ref` (HTTPS URL or repo-relative benchmark/doc path), and required `manifest_ref` (repo-relative `summary.json` for `reproduced_run` cells). Any `unverified` cell must declare `verification_path` (`public_doc`, `accuracy_harness`, `competition_bench`, or `not_applicable`) and a non-empty `blocker_reason`.'
  );
  lines.push(
    "2. Run `npm run gen:parity-matrix` to regenerate `docs/parity/devmap.md` and the `devmap-parity-overview` block in `docs/devmap/comparison.md`."
  );
  lines.push(
    "3. Run `npm run check:parity-matrix` to verify schema compliance, manifest provenance, staleness warnings, and zero Markdown drift (pass `--fail-on-stale` to enforce the 90-day freshness threshold strictly)."
  );
  lines.push("");

  return lines.join("\n");
}

/**
 * Deterministically renders the `devmap-parity-overview` block for docs/devmap/comparison.md.
 *
 * @param {Record<string, any>} data
 * @param {{ maxAgeDays?: number, asOfDate?: string }} [options]
 * @returns {string}
 */
export function renderComparisonParityOverviewBlock(data, options = {}) {
  const maxAgeDays = options.maxAgeDays ?? DEFAULT_STALENESS_DAYS;
  const asOfDate = options.asOfDate ?? data.updated_date;
  const { totalVerified, totalCells, competitorVerified, competitorTotal } = computeCoverageStats(data);
  const staleCells = findStaleCells(data, { maxAgeDays, asOfDate });
  const staleByTool = new Map();
  for (const s of staleCells) {
    staleByTool.set(s.tool_id, (staleByTool.get(s.tool_id) ?? 0) + 1);
  }
  const unverifiedSummary = computeUnverifiedSummary(data);
  const dimCount = data.dimensions.length;

  const staleNotice =
    staleCells.length > 0
      ? ` · **Stale (>${maxAgeDays}d):** ${staleCells.length} cell${staleCells.length === 1 ? "" : "s"} ([Stale Cells](../parity/devmap.md#stale-cells))`
      : ` · **Stale (>${maxAgeDays}d):** 0`;
  const unverifiedNotice =
    unverifiedSummary.total > 0
      ? ` · **Unverified paths:** ${formatUnverifiedBreakdown(unverifiedSummary.byPath)} ([Unverified Cells](../parity/devmap.md#unverified-cells))`
      : "";

  const lines = [
    `Source of truth: [\`docs/parity/devmap.json\`](../parity/devmap.json) (updated ${data.updated_date}) · **Coverage:** ${totalVerified}/${totalCells} total cells verified · ${competitorVerified}/${competitorTotal} competitor cells verified${staleNotice}${unverifiedNotice}. Full grouped matrices and citations: [DevMap Parity Matrix](../parity/devmap.md) · [Verified Citations](../parity/devmap.md#verified-citations).`,
    "",
    "| Tool | Peer group | Verified cells | Stale cells | Pinned versions | Source types |",
    "| --- | --- | ---: | ---: | --- | --- |",
  ];

  for (const tool of data.tools) {
    const toolCells = data.cells.filter((c) => c.tool_id === tool.id);
    const verified = toolCells.filter((c) => c.status === "verified");
    const staleCount = staleByTool.get(tool.id) ?? 0;
    const versions = [...new Set(verified.map((c) => c.pinned_version))];
    const sourceTypes = [...new Set(verified.map((c) => c.source_type))];
    const groupLabel = tool.category === "internal" ? "`internal`" : `\`${tool.peer_group}\``;
    const versionText = versions.length > 0 ? versions.map((v) => `\`${escapeCell(v)}\``).join(", ") : "—";
    const sourceTypeText = sourceTypes.length > 0 ? sourceTypes.map((s) => `\`${s}\``).join(", ") : "—";
    const nameCell = tool.category === "internal" ? `**${escapeCell(tool.name)}**` : escapeCell(tool.name);

    lines.push(
      `| ${nameCell} | ${groupLabel} | ${verified.length}/${dimCount} | ${staleCount} | ${versionText} | ${sourceTypeText} |`
    );
  }

  return lines.join("\n");
}

/**
 * Runs validation and either generates or checks the rendered Markdown files.
 *
 * @param {{
 *   dataPath?: string,
 *   markdownPath?: string,
 *   comparisonPath?: string | null,
 *   repoRoot?: string | null,
 *   check?: boolean,
 *   maxAgeDays?: number,
 *   asOfDate?: string,
 *   failOnStale?: boolean,
 * }} [options]
 * @returns {{
 *   ok: boolean,
 *   errors: string[],
 *   warnings: string[],
 *   staleCells: Array<Record<string, any>>,
 *   drifted: boolean,
 *   rendered?: string,
 *   comparisonRendered?: string,
 * }}
 */
export function runParityMatrix(options = {}) {
  const dataPath = options.dataPath ?? DATA_PATH;
  const markdownPath = options.markdownPath ?? MARKDOWN_PATH;
  const comparisonPath =
    options.comparisonPath !== undefined
      ? options.comparisonPath
      : options.markdownPath === undefined
        ? COMPARISON_PATH
        : null;
  const repoRoot = options.repoRoot === undefined ? REPO_ROOT : options.repoRoot;
  const check = Boolean(options.check);
  const maxAgeDays = options.maxAgeDays ?? DEFAULT_STALENESS_DAYS;
  const asOfDate = options.asOfDate;
  const failOnStale = Boolean(options.failOnStale);

  if (!fs.existsSync(dataPath)) {
    return { ok: false, errors: [`parity matrix data file not found: ${dataPath}`], warnings: [], staleCells: [], drifted: false };
  }

  let parsed;
  try {
    parsed = JSON.parse(fs.readFileSync(dataPath, "utf8"));
  } catch (err) {
    return {
      ok: false,
      errors: [`failed to parse JSON in ${dataPath}: ${err instanceof Error ? err.message : String(err)}`],
      warnings: [],
      staleCells: [],
      drifted: false,
    };
  }

  const effectiveAsOf = asOfDate ?? parsed.updated_date;
  const staleCells = findStaleCells(parsed, { maxAgeDays, asOfDate: effectiveAsOf });
  const warnings = staleCells.map(
    (s) =>
      `cell [${s.tool_name} (${s.tool_id}) × ${s.dimension_name} (${s.dimension_id})]: stale verified_date ${s.verified_date} (${s.age_days} days old > ${s.max_age_days}-day limit as of ${effectiveAsOf})`
  );

  const errors = validateParityMatrix(parsed, { repoRoot, maxAgeDays, asOfDate, failOnStale });
  if (errors.length > 0) {
    return { ok: false, errors, warnings, staleCells, drifted: false };
  }

  const rendered = renderParityMatrixMarkdown(parsed, { maxAgeDays, asOfDate: effectiveAsOf });
  let comparisonOriginal = null;
  let comparisonUpdated = null;

  if (comparisonPath !== null) {
    if (!fs.existsSync(comparisonPath)) {
      return {
        ok: false,
        errors: [`comparison Markdown file not found: ${comparisonPath}`],
        warnings,
        staleCells,
        drifted: false,
        rendered,
      };
    }
    comparisonOriginal = fs.readFileSync(comparisonPath, "utf8");
    const overviewBlock = renderComparisonParityOverviewBlock(parsed, { maxAgeDays, asOfDate: effectiveAsOf });
    try {
      comparisonUpdated = replaceGeneratedBlock(
        comparisonOriginal,
        PARITY_OVERVIEW_BLOCK_ID,
        overviewBlock
      );
    } catch (err) {
      return {
        ok: false,
        errors: [
          `failed to update "${PARITY_OVERVIEW_BLOCK_ID}" block in ${comparisonPath}: ${err instanceof Error ? err.message : String(err)}`,
        ],
        warnings,
        staleCells,
        drifted: false,
        rendered,
      };
    }
  }

  if (check) {
    const driftErrors = [];
    const actualMd = fs.existsSync(markdownPath) ? fs.readFileSync(markdownPath, "utf8") : null;
    if (actualMd !== rendered) {
      driftErrors.push(
        `parity matrix Markdown drifted from docs/parity/devmap.json (${markdownPath}). Run \`npm run gen:parity-matrix\` to regenerate.`
      );
    }
    if (comparisonPath !== null && comparisonOriginal !== comparisonUpdated) {
      driftErrors.push(
        `parity overview block "${PARITY_OVERVIEW_BLOCK_ID}" drifted in ${comparisonPath}. Run \`npm run gen:parity-matrix\` to regenerate.`
      );
    }
    if (driftErrors.length > 0) {
      return {
        ok: false,
        errors: driftErrors,
        warnings,
        staleCells,
        drifted: true,
        rendered,
        comparisonRendered: comparisonUpdated ?? undefined,
      };
    }
    return {
      ok: true,
      errors: [],
      warnings,
      staleCells,
      drifted: false,
      rendered,
      comparisonRendered: comparisonUpdated ?? undefined,
    };
  }

  fs.writeFileSync(markdownPath, rendered, "utf8");
  if (comparisonPath !== null && comparisonUpdated !== null && comparisonOriginal !== comparisonUpdated) {
    fs.writeFileSync(comparisonPath, comparisonUpdated, "utf8");
  }
  return {
    ok: true,
    errors: [],
    warnings,
    staleCells,
    drifted: false,
    rendered,
    comparisonRendered: comparisonUpdated ?? undefined,
  };
}

/**
 * Parses CLI arguments for check-parity-matrix.mjs.
 * @param {string[]} args
 * @returns {{ check: boolean, failOnStale: boolean, maxAgeDays: number, asOfDate: string | undefined }}
 */
function parseCliArgs(args) {
  let check = false;
  let failOnStale = false;
  let maxAgeDays = DEFAULT_STALENESS_DAYS;
  let asOfDate;
  const unknownArgs = [];

  for (let i = 0; i < args.length; i++) {
    const arg = args[i];
    if (arg === "--check") {
      check = true;
    } else if (arg === "--fail-on-stale") {
      failOnStale = true;
    } else if (arg === "--max-age-days" || arg.startsWith("--max-age-days=")) {
      const raw = arg.includes("=") ? arg.slice("--max-age-days=".length) : args[++i];
      const parsedNum = Number(raw);
      if (raw === undefined || raw === "" || !Number.isInteger(parsedNum) || parsedNum < 0) {
        console.error(`Invalid value for --max-age-days: ${JSON.stringify(raw)} (expected non-negative integer)`);
        process.exit(2);
      }
      maxAgeDays = parsedNum;
    } else if (arg === "--as-of" || arg.startsWith("--as-of=")) {
      const raw = arg.includes("=") ? arg.slice("--as-of=".length) : args[++i];
      if (!isValidIsoDate(raw)) {
        console.error(`Invalid value for --as-of: ${JSON.stringify(raw)} (expected YYYY-MM-DD)`);
        process.exit(2);
      }
      asOfDate = raw;
    } else {
      unknownArgs.push(arg);
    }
  }

  if (unknownArgs.length > 0) {
    console.error(`Unknown argument(s): ${unknownArgs.join(", ")}`);
    console.error(
      "Usage: node scripts/check-parity-matrix.mjs [--check] [--fail-on-stale] [--max-age-days N] [--as-of YYYY-MM-DD]"
    );
    process.exit(2);
  }

  return { check, failOnStale, maxAgeDays, asOfDate };
}

function main() {
  const { check, failOnStale, maxAgeDays, asOfDate } = parseCliArgs(process.argv.slice(2));

  const result = runParityMatrix({ check, failOnStale, maxAgeDays, asOfDate });
  if (!result.ok) {
    console.error("Parity matrix validation failed:");
    for (const err of result.errors) {
      console.error(`  - ${err}`);
    }
    process.exit(1);
  }

  if (result.warnings.length > 0) {
    console.warn(
      `Parity matrix staleness warning (${result.warnings.length} cell${result.warnings.length === 1 ? "" : "s"} older than ${maxAgeDays} days):`
    );
    for (const warn of result.warnings) {
      console.warn(`  - ${warn}`);
    }
  }

  if (check) {
    console.log(
      "Parity matrix JSON is valid and docs/parity/devmap.md and docs/devmap/comparison.md are up to date."
    );
  } else {
    console.log(
      "Validated docs/parity/devmap.json and generated docs/parity/devmap.md and docs/devmap/comparison.md."
    );
  }
}

if (process.argv[1] && path.resolve(process.argv[1]) === __filename) {
  main();
}
