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
import { loadRunManifest, replaceGeneratedBlock } from "./gen-benchmark-docs.mjs";

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);

export const REPO_ROOT = path.resolve(__dirname, "..");
export const DATA_PATH = path.join(REPO_ROOT, "docs", "parity", "devmap.json");
export const MARKDOWN_PATH = path.join(REPO_ROOT, "docs", "parity", "devmap.md");
export const COMPARISON_PATH = path.join(REPO_ROOT, "docs", "devmap", "comparison.md");
export const PARITY_OVERVIEW_BLOCK_ID = "devmap-parity-overview";

export const SCHEMA_VERSION = 3;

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
];

const VALID_CATEGORIES = new Set(["internal", "competitor"]);
const VALID_PEER_GROUPS = new Set(PEER_GROUPS);
const VALID_STATUSES = new Set(["verified", "unverified"]);
const VALID_SOURCE_TYPES = new Set(["public_doc", "reproduced_run"]);
const ISO_DATE_RE = /^(\d{4})-(\d{2})-(\d{2})$/;
const SEMVER_OR_TAG_RE =
  /^(?:[a-z0-9][a-z0-9._-]*-)?v?\d+\.\d+(?:\.\d+)?(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?$/i;
const COMMIT_HASH_RE = /^[0-9a-f]{7,40}$/i;

const MANIFEST_TOOL_ALIASES = {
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
  // or "orbit 0.163.0-38-g3d379c2"
  const bannerVerMatch = /^[a-z0-9._-]+\s+(v?\d+\.\d+(?:\.\d+)?(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?)(?:\s|$)/i.exec(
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
 * Loads a competition summary.json manifest strictly read-only, supporting both
 * canonical v1 manifests and legacy multi-repo runs (e.g. 20260914-v0.2.2).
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
    if (raw && raw.schema_version === 1) {
      if (typeof raw.run_date !== "string" || !isValidIsoDate(raw.run_date)) {
        result = { error: `manifest has invalid or missing "run_date": ${JSON.stringify(raw.run_date)}` };
      } else if (!raw.tools || typeof raw.tools !== "object" || Array.isArray(raw.tools)) {
        result = { error: 'manifest is missing "tools" object' };
      } else {
        result = { manifest: raw };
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

/**
 * Validates the parsed devmap.json structure and all cell invariants.
 *
 * @param {unknown} data
 * @param {{ repoRoot?: string | null }} [options]
 * @returns {string[]} list of validation error messages (empty when valid)
 */
export function validateParityMatrix(data, options = {}) {
  const repoRoot = options.repoRoot === undefined ? REPO_ROOT : options.repoRoot;
  const errors = [];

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

      if (c.manifest_ref !== undefined) {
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
              if (!toolInfo || typeof toolInfo.version !== "string") {
                errors.push(
                  `${prefix}: tool "${toolId}" not found with a version in manifest ${c.manifest_ref}`
                );
              } else if (
                typeof c.pinned_version === "string" &&
                isValidPinnedVersion(c.pinned_version) &&
                !matchesManifestVersion(c.pinned_version, toolInfo.version)
              ) {
                errors.push(
                  `${prefix}: "pinned_version" (${c.pinned_version}) does not match manifest tool version (${toolInfo.version}) in ${c.manifest_ref}`
                );
              }
            }
          }
        }
      }
    }
  }

  // Verify complete matrix coverage (80 competitor cells, 88 total cells)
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
 * @returns {string[]}
 */
function renderGroupTable(tools, dimensions, cellLookup) {
  const lines = [];
  const headerCells = ["Dimension", ...tools.map((t) => escapeCell(t.name))];
  lines.push(`| ${headerCells.join(" | ")} |`);
  lines.push(`| ${headerCells.map(() => "---").join(" | ")} |`);

  for (const dim of dimensions) {
    const row = [`**${escapeCell(dim.name)}**`];
    for (const tool of tools) {
      const cell = cellLookup.get(`${tool.id}::${dim.id}`);
      if (!cell || cell.status !== "verified") {
        row.push("`unverified`");
      } else {
        const { href } = formatSourceLink(cell.source_ref);
        const summary = escapeCell(cell.summary);
        const version = escapeCell(cell.pinned_version);
        row.push(`${summary} ([${version}, ${cell.verified_date}](${href}))`);
      }
    }
    lines.push(`| ${row.join(" | ")} |`);
  }
  return lines;
}

/**
 * Deterministically renders docs/parity/devmap.md from a validated devmap.json object.
 *
 * @param {Record<string, any>} data
 * @returns {string}
 */
export function renderParityMatrixMarkdown(data) {
  const cellLookup = new Map();
  for (const cell of data.cells) {
    cellLookup.set(`${cell.tool_id}::${cell.dimension_id}`, cell);
  }

  const { totalVerified, totalCells, competitorVerified, competitorTotal } = computeCoverageStats(data);
  const internalTools = data.tools.filter((t) => t.category === "internal");

  const lines = [
    "<!-- Generated by scripts/check-parity-matrix.mjs from docs/parity/devmap.json. DO NOT EDIT DIRECTLY. -->",
    "",
    "# DevMap Parity Matrix",
    "",
    "Versioned, source-cited capability parity matrix comparing **DevMap** against 10 peers (5 code-intelligence tools and 5 local code-graph tools) across 8 capability dimensions. PR review parity is tracked separately in [`docs/parity/pr-review.md`](pr-review.md).",
    "",
    "- **Source data:** [`docs/parity/devmap.json`](devmap.json)",
    `- **Last updated:** ${data.updated_date}`,
    `- **Coverage:** ${totalVerified}/${totalCells} total cells verified · ${competitorVerified}/${competitorTotal} competitor cells verified`,
    "- **Regenerate:** `npm run gen:parity-matrix`",
    "- **Validate in CI:** `npm run check:parity-matrix`",
    "",
    "Every cell without a pinned version, ISO verification date (`YYYY-MM-DD`), and dated public source or reproduced benchmark run is explicitly marked `unverified`.",
    "",
    "## Parity Matrix",
  ];

  for (const group of PEER_GROUPS) {
    const groupPeers = data.tools.filter((t) => t.category === "competitor" && t.peer_group === group);
    lines.push("");
    lines.push(`### ${PEER_GROUP_LABELS[group]}`);
    lines.push("");
    lines.push(...renderGroupTable([...internalTools, ...groupPeers], data.dimensions, cellLookup));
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
      lines.push(
        `| ${escapeCell(tool.name)} | ${escapeCell(dim.name)} | \`${escapeCell(cell.pinned_version)}\` | ${cell.verified_date} | \`${cell.source_type}\` | [${escapeCell(label)}](${href}) |`
      );
    }
  }

  lines.push("");
  lines.push("## Updating This Matrix");
  lines.push("");
  lines.push(
    '1. Edit `docs/parity/devmap.json` and update the target cell with `status: "verified"`, `summary`, `pinned_version` (semver, release tag, or 7–40 char hex commit hash), `verified_date` (`YYYY-MM-DD`), `source_type` (`public_doc` or `reproduced_run`), `source_ref` (HTTPS URL or repo-relative benchmark/doc path), and optional `manifest_ref` (repo-relative `summary.json` for `reproduced_run` cells).'
  );
  lines.push(
    "2. Run `npm run gen:parity-matrix` to regenerate `docs/parity/devmap.md` and the `devmap-parity-overview` block in `docs/devmap/comparison.md`."
  );
  lines.push("3. Run `npm run check:parity-matrix` to verify schema compliance, manifest provenance, and zero Markdown drift.");
  lines.push("");

  return lines.join("\n");
}

/**
 * Deterministically renders the `devmap-parity-overview` block for docs/devmap/comparison.md.
 *
 * @param {Record<string, any>} data
 * @returns {string}
 */
export function renderComparisonParityOverviewBlock(data) {
  const { totalVerified, totalCells, competitorVerified, competitorTotal } = computeCoverageStats(data);
  const dimCount = data.dimensions.length;

  const lines = [
    `Source of truth: [\`docs/parity/devmap.json\`](../parity/devmap.json) (updated ${data.updated_date}) · **Coverage:** ${totalVerified}/${totalCells} total cells verified · ${competitorVerified}/${competitorTotal} competitor cells verified. Full grouped matrices and citations: [DevMap Parity Matrix](../parity/devmap.md) · [Verified Citations](../parity/devmap.md#verified-citations).`,
    "",
    "| Tool | Peer group | Verified cells | Pinned versions | Source types |",
    "| --- | --- | ---: | --- | --- |",
  ];

  for (const tool of data.tools) {
    const toolCells = data.cells.filter((c) => c.tool_id === tool.id);
    const verified = toolCells.filter((c) => c.status === "verified");
    const versions = [...new Set(verified.map((c) => c.pinned_version))];
    const sourceTypes = [...new Set(verified.map((c) => c.source_type))];
    const groupLabel = tool.category === "internal" ? "`internal`" : `\`${tool.peer_group}\``;
    const versionText = versions.length > 0 ? versions.map((v) => `\`${escapeCell(v)}\``).join(", ") : "—";
    const sourceTypeText = sourceTypes.length > 0 ? sourceTypes.map((s) => `\`${s}\``).join(", ") : "—";
    const nameCell = tool.category === "internal" ? `**${escapeCell(tool.name)}**` : escapeCell(tool.name);

    lines.push(
      `| ${nameCell} | ${groupLabel} | ${verified.length}/${dimCount} | ${versionText} | ${sourceTypeText} |`
    );
  }

  return lines.join("\n");
}

/**
 * Runs validation and either generates or checks the rendered Markdown files.
 *
 * @param {{ dataPath?: string, markdownPath?: string, comparisonPath?: string | null, repoRoot?: string | null, check?: boolean }} [options]
 * @returns {{ ok: boolean, errors: string[], drifted: boolean, rendered?: string, comparisonRendered?: string }}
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

  if (!fs.existsSync(dataPath)) {
    return { ok: false, errors: [`parity matrix data file not found: ${dataPath}`], drifted: false };
  }

  let parsed;
  try {
    parsed = JSON.parse(fs.readFileSync(dataPath, "utf8"));
  } catch (err) {
    return {
      ok: false,
      errors: [`failed to parse JSON in ${dataPath}: ${err instanceof Error ? err.message : String(err)}`],
      drifted: false,
    };
  }

  const errors = validateParityMatrix(parsed, { repoRoot });
  if (errors.length > 0) {
    return { ok: false, errors, drifted: false };
  }

  const rendered = renderParityMatrixMarkdown(parsed);
  let comparisonOriginal = null;
  let comparisonUpdated = null;

  if (comparisonPath !== null) {
    if (!fs.existsSync(comparisonPath)) {
      return {
        ok: false,
        errors: [`comparison Markdown file not found: ${comparisonPath}`],
        drifted: false,
        rendered,
      };
    }
    comparisonOriginal = fs.readFileSync(comparisonPath, "utf8");
    const overviewBlock = renderComparisonParityOverviewBlock(parsed);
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
        drifted: true,
        rendered,
        comparisonRendered: comparisonUpdated ?? undefined,
      };
    }
    return {
      ok: true,
      errors: [],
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
    drifted: false,
    rendered,
    comparisonRendered: comparisonUpdated ?? undefined,
  };
}

function main() {
  const args = process.argv.slice(2);
  const check = args.includes("--check");
  const unknownArgs = args.filter((arg) => arg !== "--check");
  if (unknownArgs.length > 0) {
    console.error(`Unknown argument(s): ${unknownArgs.join(", ")}`);
    console.error("Usage: node scripts/check-parity-matrix.mjs [--check]");
    process.exit(2);
  }

  const result = runParityMatrix({ check });
  if (!result.ok) {
    console.error("Parity matrix validation failed:");
    for (const err of result.errors) {
      console.error(`  - ${err}`);
    }
    process.exit(1);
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
