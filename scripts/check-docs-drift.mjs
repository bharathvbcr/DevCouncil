#!/usr/bin/env node
/**
 * Docs-drift checker for DevCouncil.
 *
 * Compares tracked DevCouncil documentation against live source-of-truth files:
 *   - protocols/schema-versions/v1.json (schema numbers)
 *   - rust/devmap-serve/src/mcp.rs (TOOLS array count)
 *   - tracked local Markdown links under docs/ and README.md
 *
 * Runs cleanly on a standalone DevCouncil checkout with no sibling repos
 * (GitPulse / Manvi) and no network access.
 */

import { execFileSync } from "node:child_process";
import { existsSync, readFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
export const DEFAULT_REPO_ROOT = path.resolve(__dirname, "..");

/**
 * Reads live schema version numbers from `protocols/schema-versions/v1.json`.
 */
export function readSchemaVersions(repoRoot = DEFAULT_REPO_ROOT) {
  const manifestPath = path.join(repoRoot, "protocols", "schema-versions", "v1.json");
  const raw = JSON.parse(readFileSync(manifestPath, "utf8"));
  const devmapStoreCurrent = raw?.devmap_store?.current_schema_version;
  const devmapStoreMinReader = raw?.devmap_store?.min_reader_schema_version;
  const dcStoreSchema = raw?.dc_store?.schema_version;
  const workbenchSchema = raw?.dc_store?.workbench_schema;

  for (const [label, value] of [
    ["devmap_store.current_schema_version", devmapStoreCurrent],
    ["devmap_store.min_reader_schema_version", devmapStoreMinReader],
    ["dc_store.schema_version", dcStoreSchema],
    ["dc_store.workbench_schema", workbenchSchema],
  ]) {
    if (!Number.isInteger(value)) {
      throw new Error(`protocols/schema-versions/v1.json missing integer ${label}`);
    }
  }

  return {
    devmapStoreCurrent,
    devmapStoreMinReader,
    dcStoreSchema,
    workbenchSchema,
  };
}

/**
 * Counts declared MCP tools in `rust/devmap-serve/src/mcp.rs` `const TOOLS`,
 * whether it is the `ToolDef` struct table or the older `(name, cmd)` tuples.
 */
export function countMcpTools(repoRoot = DEFAULT_REPO_ROOT) {
  const mcpPath = path.join(repoRoot, "rust", "devmap-serve", "src", "mcp.rs");
  const source = readFileSync(mcpPath, "utf8");
  const block = /const\s+TOOLS\s*:\s*&\[(?:ToolDef|\(&str,\s*&str\))\]\s*=\s*&\[([\s\S]*?)\n\];/.exec(source);
  if (!block) {
    throw new Error("Could not find `const TOOLS` array in rust/devmap-serve/src/mcp.rs");
  }
  const entries = [
    ...block[1].matchAll(/\(\s*"(devmap_[^"]+)"\s*,\s*"[^"]+"\s*\)|\bname:\s*"(devmap_[^"]+)"/g),
  ];
  if (entries.length === 0) {
    throw new Error("`const TOOLS` in rust/devmap-serve/src/mcp.rs matched 0 tool entries");
  }
  return entries.length;
}

/**
 * Counts the tools `devmap mcp` serves by default: those the tool manifest puts
 * in the `core` profile.
 * @param {string} [repoRoot]
 * @returns {number}
 */
export function countCoreMcpTools(repoRoot = DEFAULT_REPO_ROOT) {
  const file = path.join(repoRoot, "protocols", "devmap", "tools.v1.json");
  const { tools } = JSON.parse(fs.readFileSync(file, "utf8"));
  const core = tools.filter((/** @type {{ profiles?: string[] }} */ t) => t.profiles?.includes("core"));
  if (core.length === 0) throw new Error(`${file}: no tool is in the "core" profile`);
  return core.length;
}

/**
 * Checks a single document's text against expected live numbers and invariants.
 * Returns an array of human-readable drift messages naming the file and mismatch.
 */
export function checkDocumentClaims(docPath, text, { schemas, mcpToolCount }) {
  const failures = [];
  const expectMatch = (pattern, label, checkFn) => {
    const matches = [...text.matchAll(pattern)];
    if (matches.length === 0) {
      failures.push(`${docPath}: missing expected ${label} statement`);
      return;
    }
    for (const match of matches) {
      checkFn(match);
    }
  };

  if (docPath === "docs/STACK.md") {
    expectMatch(/DevCouncil\s+`devmap`\s+\((\d+)\s+MCP tools\)/g, "DevMap MCP tool count", (m) => {
      const found = Number(m[1]);
      if (found !== mcpToolCount) {
        failures.push(`${docPath}: reports ${found} MCP tools; live mcp.rs declares ${mcpToolCount}`);
      }
    });
    expectMatch(
      /`dc-store`\s+defines\s+`SCHEMA_VERSION`\s+(\d+)\s+and\s+`WORKBENCH_SCHEMA`\s+(\d+)/g,
      "dc-store / workbench schema",
      (m) => {
        const dcStore = Number(m[1]);
        const workbench = Number(m[2]);
        if (dcStore !== schemas.dcStoreSchema) {
          failures.push(
            `${docPath}: reports dc-store SCHEMA_VERSION ${dcStore}; v1.json has ${schemas.dcStoreSchema}`,
          );
        }
        if (workbench !== schemas.workbenchSchema) {
          failures.push(
            `${docPath}: reports WORKBENCH_SCHEMA ${workbench}; v1.json has ${schemas.workbenchSchema}`,
          );
        }
      },
    );
    expectMatch(
      /`CURRENT_SCHEMA_VERSION`\s+is\s+(\d+)\s+and\s+`MIN_READER_SCHEMA_VERSION`\s+is\s+(\d+)/g,
      "devmap-store compatibility window",
      (m) => {
        const current = Number(m[1]);
        const minReader = Number(m[2]);
        if (current !== schemas.devmapStoreCurrent) {
          failures.push(
            `${docPath}: reports CURRENT_SCHEMA_VERSION ${current}; v1.json has ${schemas.devmapStoreCurrent}`,
          );
        }
        if (minReader !== schemas.devmapStoreMinReader) {
          failures.push(
            `${docPath}: reports MIN_READER_SCHEMA_VERSION ${minReader}; v1.json has ${schemas.devmapStoreMinReader}`,
          );
        }
      },
    );
  } else if (docPath === "docs/project-status.md") {
    expectMatch(/(\d+)-tool MCP/g, "DevMap MCP tool count", (m) => {
      const found = Number(m[1]);
      if (found !== mcpToolCount) {
        failures.push(`${docPath}: reports ${found}-tool MCP; live mcp.rs declares ${mcpToolCount}`);
      }
    });
    expectMatch(/store schema (\d+) \(reader floor (\d+)\)/g, "devmap-store schema", (m) => {
      const current = Number(m[1]);
      const minReader = Number(m[2]);
      if (current !== schemas.devmapStoreCurrent) {
        failures.push(
          `${docPath}: reports store schema ${current}; v1.json has ${schemas.devmapStoreCurrent}`,
        );
      }
      if (minReader !== schemas.devmapStoreMinReader) {
        failures.push(
          `${docPath}: reports reader floor ${minReader}; v1.json has ${schemas.devmapStoreMinReader}`,
        );
      }
    });
    expectMatch(/leases \(schema (\d+)/g, "dc-store schema", (m) => {
      const found = Number(m[1]);
      if (found !== schemas.dcStoreSchema) {
        failures.push(
          `${docPath}: reports dc-store schema ${found}; v1.json has ${schemas.dcStoreSchema}`,
        );
      }
    });
    expectMatch(/`workbench_schema`\s+(\d+)/g, "workbench_schema", (m) => {
      const found = Number(m[1]);
      if (found !== schemas.workbenchSchema) {
        failures.push(
          `${docPath}: reports workbench_schema ${found}; v1.json has ${schemas.workbenchSchema}`,
        );
      }
    });
  } else if (docPath === "docs/architecture.md") {
    expectMatch(/(\d+)\s+Read-Only MCP Tools/g, "DevMap MCP diagram tool count", (m) => {
      const found = Number(m[1]);
      if (found !== mcpToolCount) {
        failures.push(
          `${docPath}: diagram reports ${found} Read-Only MCP Tools; live mcp.rs declares ${mcpToolCount}`,
        );
      }
    });
    expectMatch(/CLI\/MCP \((\d+)\s+tools\)/g, "DevMap CLI/MCP tool count", (m) => {
      const found = Number(m[1]);
      if (found !== mcpToolCount) {
        failures.push(
          `${docPath}: reports CLI/MCP (${found} tools); live mcp.rs declares ${mcpToolCount}`,
        );
      }
    });
    expectMatch(
      /SQLite persistence \(schema (\d+), reader floor (\d+)\)/g,
      "devmap-store SQLite schema",
      (m) => {
        const current = Number(m[1]);
        const minReader = Number(m[2]);
        if (current !== schemas.devmapStoreCurrent) {
          failures.push(
            `${docPath}: reports SQLite persistence schema ${current}; v1.json has ${schemas.devmapStoreCurrent}`,
          );
        }
        if (minReader !== schemas.devmapStoreMinReader) {
          failures.push(
            `${docPath}: reports SQLite persistence reader floor ${minReader}; v1.json has ${schemas.devmapStoreMinReader}`,
          );
        }
      },
    );
  } else if (docPath === "docs/cli-reference.md") {
    expectMatch(/dc-store schema (\d+)/g, "dc-store schema", (m) => {
      const found = Number(m[1]);
      if (found !== schemas.dcStoreSchema) {
        failures.push(
          `${docPath}: reports dc-store schema ${found}; v1.json has ${schemas.dcStoreSchema}`,
        );
      }
    });
    expectMatch(/workbench schema (\d+)/g, "workbench schema", (m) => {
      const found = Number(m[1]);
      if (found !== schemas.workbenchSchema) {
        failures.push(
          `${docPath}: reports workbench schema ${found}; v1.json has ${schemas.workbenchSchema}`,
        );
      }
    });
    if (/Go\s+Codex\s+adapter\s+remains\s+comment-only/i.test(text)) {
      failures.push(
        `${docPath}: still claims the Go Codex adapter is comment-only (live integrate.go delegates to devmap integrate codex)`,
      );
    }
  } else if (docPath === "docs/parity/devmap.json") {
    let parsed;
    try {
      parsed = JSON.parse(text);
    } catch (err) {
      failures.push(`${docPath}: invalid JSON (${err instanceof Error ? err.message : String(err)})`);
      return failures;
    }
    const cells = Array.isArray(parsed?.cells) ? parsed.cells : [];
    const devmapCells = cells.filter((c) => c && c.tool_id === "devmap");
    const mcpCell = devmapCells.find((c) => c.dimension_id === "mcp_tool_coverage");
    if (!mcpCell || typeof mcpCell.summary !== "string") {
      failures.push(`${docPath}: missing DevMap mcp_tool_coverage cell summary`);
    } else {
      const m = /\b(\d+)\s+(?:native\s+)?MCP tools\b/i.exec(mcpCell.summary);
      if (!m) {
        failures.push(`${docPath}: DevMap mcp_tool_coverage summary missing MCP tool count`);
      } else if (Number(m[1]) !== mcpToolCount) {
        failures.push(
          `${docPath}: DevMap mcp_tool_coverage reports ${Number(m[1])} MCP tools; live mcp.rs declares ${mcpToolCount}`,
        );
      }
    }

    let schemaMentions = 0;
    for (const cell of devmapCells) {
      if (typeof cell.summary !== "string") continue;
      for (const m of cell.summary.matchAll(/\bschema\s+(\d+)\b/gi)) {
        schemaMentions++;
        const found = Number(m[1]);
        if (found !== schemas.devmapStoreCurrent) {
          failures.push(
            `${docPath}: DevMap ${cell.dimension_id} reports store schema ${found}; v1.json has ${schemas.devmapStoreCurrent}`,
          );
        }
      }
      for (const m of cell.summary.matchAll(/\breader floor\s+(\d+)\b/gi)) {
        const found = Number(m[1]);
        if (found !== schemas.devmapStoreMinReader) {
          failures.push(
            `${docPath}: DevMap ${cell.dimension_id} reports reader floor ${found}; v1.json has ${schemas.devmapStoreMinReader}`,
          );
        }
      }
    }
    if (schemaMentions === 0) {
      failures.push(`${docPath}: missing expected DevMap devmap-store schema version statement`);
    }
  }

  return failures;
}

/**
 * Strips fenced code blocks and inline code spans so literal syntax examples
 * like `` `[text](target)` `` are not treated as live Markdown links.
 */
function stripCode(markdown) {
  return markdown.replace(/```[\s\S]*?```/g, "").replace(/`[^`\n]*`/g, "");
}

/**
 * Finds broken local Markdown links within a single document.
 * Links resolving outside `repoRoot` (e.g. sibling-repo links `../../GitPulse/...`)
 * are skipped so CI does not require sibling repository checkouts.
 */
export function findBrokenLocalLinksInDoc(docPath, text, repoRoot = DEFAULT_REPO_ROOT) {
  const broken = [];
  let checked = 0;
  const fullDocPath = path.join(repoRoot, docPath);
  const docDir = path.dirname(fullDocPath);
  const resolvedRoot = path.resolve(repoRoot);
  const stripped = stripCode(text);

  for (const match of stripped.matchAll(/\[[^\]\n]*\]\(([^)\n]+)\)|(?:href|src)="([^"]+)"/g)) {
    const rawHref = (match[1] ?? match[2]).trim().replace(/^<|>$/g, "");
    // Strip optional Markdown link title: [text](path "title")
    const href = rawHref.split(/\s+/)[0];
    if (!href || /^[\w+.-]+:|^\/\//.test(href) || href.startsWith("#")) continue;

    const clean = href.split(/[?#]/)[0];
    if (!clean) continue;

    let decoded;
    try {
      decoded = decodeURIComponent(clean);
    } catch {
      decoded = clean;
    }

    const target = path.resolve(docDir, decoded);
    const relToRoot = path.relative(resolvedRoot, target);
    // Skip sibling-repo links that intentionally escape this repository.
    if (relToRoot.startsWith("..") || path.isAbsolute(relToRoot)) continue;

    checked++;
    if (!existsSync(target)) {
      broken.push(`${docPath}: broken local link "${href}"`);
    }
  }

  return { checked, broken };
}

/**
 * Lists tracked Markdown docs in DevCouncil (`docs/` and `README.md`).
 */
export function listTrackedDocs(repoRoot = DEFAULT_REPO_ROOT) {
  const raw = execFileSync("git", ["ls-files", "-z", "--", "*.md"], {
    cwd: repoRoot,
    encoding: "utf8",
    timeout: 5_000,
  });
  return raw
    .split("\0")
    .filter((name) => name && /^(docs\/|README\.md$)/.test(name))
    .sort();
}

export const CHECKED_CLAIM_DOCS = [
  "docs/STACK.md",
  "docs/project-status.md",
  "docs/architecture.md",
  "docs/cli-reference.md",
  "docs/parity/devmap.json",
];

/**
 * Runs all docs-drift checks against `repoRoot`.
 */
export function checkDocsDrift(repoRoot = DEFAULT_REPO_ROOT) {
  const schemas = readSchemaVersions(repoRoot);
  const mcpToolCount = countMcpTools(repoRoot);
  const failures = [];

  for (const docPath of CHECKED_CLAIM_DOCS) {
    const full = path.join(repoRoot, docPath);
    if (!existsSync(full)) {
      failures.push(`${docPath}: file is missing`);
      continue;
    }
    const text = readFileSync(full, "utf8");
    failures.push(...checkDocumentClaims(docPath, text, { schemas, mcpToolCount }));
  }

  const trackedDocs = listTrackedDocs(repoRoot);
  let linksChecked = 0;
  for (const docPath of trackedDocs) {
    const full = path.join(repoRoot, docPath);
    if (!existsSync(full)) continue;
    const text = readFileSync(full, "utf8");
    const { checked, broken } = findBrokenLocalLinksInDoc(docPath, text, repoRoot);
    linksChecked += checked;
    failures.push(...broken);
  }

  if (linksChecked === 0) {
    failures.push("local Markdown link check inspected 0 links");
  }

  return {
    schemas,
    mcpToolCount,
    docsChecked: trackedDocs.length,
    linksChecked,
    failures,
  };
}

function main() {
  const result = checkDocsDrift(DEFAULT_REPO_ROOT);
  if (result.failures.length > 0) {
    console.error("Docs-drift check failed:");
    for (const failure of result.failures) {
      console.error(`  - ${failure}`);
    }
    return 1;
  }
  console.log(
    `Docs-drift check passed (${result.docsChecked} docs, ${result.linksChecked} local links, ` +
      `devmap-store ${result.schemas.devmapStoreCurrent}/${result.schemas.devmapStoreMinReader}, ` +
      `dc-store ${result.schemas.dcStoreSchema}, workbench ${result.schemas.workbenchSchema}, ` +
      `${result.mcpToolCount} MCP tools).`,
  );
  return 0;
}

if (
  process.argv[1] &&
  path.resolve(process.argv[1]) === path.resolve(fileURLToPath(import.meta.url))
) {
  process.exit(main());
}
