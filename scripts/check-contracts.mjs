#!/usr/bin/env node
/**
 * Self-contained shared contracts conformance check for DevCouncil.
 *
 * Verifies without requiring sibling checkouts:
 * 1. `packages/shared-contracts/manifest.json` SHA-256 integrity for all contract files and bundle digest.
 * 2. `protocols/schema-versions/v1.json` matches `packages/shared-contracts/schema-versions/v1.json` byte-for-byte.
 * 3. DevCouncil Rust constants match `packages/shared-contracts/schema-versions/v1.json`
 *    (including `DC_GRAPH_VERSION` / `csr_graph_version` and `RESOLUTION_REUSE_EPOCH` / `resolution_reuse_epoch`).
 * 4. `rust/devmap-serve/src/mcp.rs` `TOOLS` matches `packages/shared-contracts/devmap-tools.json` `upstream_tools`.
 */
import { existsSync, readFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { readDevmapTools, readSchemaVersions, verifyManifest, verifyReleaseTrainManifest } from "../packages/shared-contracts/index.mjs";

const DEFAULT_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");

/**
 * Extracts one `pub const NAME: <int | &str> = <val>;` from Rust source text.
 * @param {string} src
 * @param {string} name
 * @returns {number | string | null}
 */
function rustConst(src, name) {
  const re = new RegExp(`pub(?:\\([^)]*\\))?\\s+const\\s+${name}:\\s*(?:[iu](?:8|16|32|64|size)\\s*=\\s*(\\d+)|&(?:'static\\s+)?str\\s*=\\s*"([^"]+)")\\s*;`);
  const m = re.exec(src);
  if (!m) return null;
  return m[1] !== undefined ? Number(m[1]) : m[2];
}

/**
 * @param {string} [root]
 * @returns {{ ok: boolean, version: string, digest: string, errors: string[] }}
 */
export function checkContracts(root = DEFAULT_ROOT) {
  const pkgDir = path.join(root, "packages", "shared-contracts");
  const errors = [];

  if (!existsSync(path.join(pkgDir, "manifest.json"))) {
    return { ok: false, version: "", digest: "", errors: [`missing ${path.join(pkgDir, "manifest.json")}`] };
  }

  const manifestResult = verifyManifest(pkgDir);
  errors.push(...manifestResult.errors);

  const pkgV1Path = path.join(pkgDir, "schema-versions", "v1.json");
  const repoV1Path = path.join(root, "protocols", "schema-versions", "v1.json");
  if (!existsSync(repoV1Path)) {
    errors.push(`missing ${repoV1Path}`);
  } else if (readFileSync(repoV1Path, "utf8") !== readFileSync(pkgV1Path, "utf8")) {
    errors.push("protocols/schema-versions/v1.json differs from packages/shared-contracts/schema-versions/v1.json");
  }

  const releaseTrainResult = verifyReleaseTrainManifest(pkgDir, {
    repoReleaseTrainPath: path.join(root, "protocols", "release-train", "v1.json"),
  });
  errors.push(...releaseTrainResult.errors);

  const v1 = readSchemaVersions(pkgDir);
  /** @type {Array<{ file: string, constant: string, expected: number | string }>} */
  const checks = [
    { file: "rust/devmap-store/src/schema.rs", constant: "CURRENT_SCHEMA_VERSION", expected: v1.devmap_store.current_schema_version },
    { file: "rust/devmap-store/src/schema.rs", constant: "MIN_READER_SCHEMA_VERSION", expected: v1.devmap_store.min_reader_schema_version },
    { file: "rust/devmap-extract/src/cache.rs", constant: "EXTRACTION_SCHEMA_VERSION", expected: String(v1.devmap_formats.extraction_schema_version) },
    { file: "rust/devmap-query/src/code_graph.rs", constant: "CODE_GRAPH_SCHEMA_VERSION", expected: v1.devmap_formats.code_graph_schema_version },
    { file: "rust/devmap-resolve/src/resolver/resolve_all.rs", constant: "RESOLUTION_REUSE_EPOCH", expected: String(v1.devmap_formats.resolution_reuse_epoch) },
    { file: "rust/devmap-query/src/stacked.rs", constant: "STACK_FORMAT_VERSION", expected: v1.devmap_formats.stack_lease_format },
    { file: "rust/devmap-query/src/contract.rs", constant: "HOST_CONTRACT_VERSION", expected: v1.devmap_formats.host_contract_version },
    { file: "rust/devmap-query/src/contract.rs", constant: "MERGE_TRAIN_CONTRACT_VERSION", expected: v1.devmap_formats.merge_train_contract_version },
    { file: "rust/devmap-store/src/csr/graph.rs", constant: "DC_GRAPH_VERSION", expected: v1.devmap_formats.csr_graph_version },
    { file: "rust/dc-store/src/lib.rs", constant: "SCHEMA_VERSION", expected: v1.dc_store.schema_version },
    { file: "rust/dc-store/src/workbench/mod.rs", constant: "WORKBENCH_SCHEMA", expected: v1.dc_store.workbench_schema },
    { file: "rust/dc-evidence/src/lib.rs", constant: "SCHEMA_VERSION", expected: v1.dc_evidence.schema_version },
    { file: "rust/dc-grep/src/lib.rs", constant: "SCHEMA_VERSION", expected: v1.dc_grep.schema_version },
    { file: "rust/dc-grep/src/index.rs", constant: "CACHE_SCHEMA", expected: v1.dc_grep.cache_schema },
    { file: "rust/dc-grep/src/lexical/store.rs", constant: "SCHEMA", expected: v1.dc_grep.lexical_schema },
    { file: "rust/dc-grep/src/lexical/ingest.rs", constant: "ENCODED_SCHEMA", expected: v1.dc_grep.lexical_encoded_schema },
  ];

  for (const { file, constant, expected } of checks) {
    const full = path.join(root, file);
    if (!existsSync(full)) {
      errors.push(`missing ${file}`);
      continue;
    }
    const actual = rustConst(readFileSync(full, "utf8"), constant);
    if (actual === null) {
      errors.push(`${file}: constant ${constant} not found`);
    } else if (actual !== expected) {
      errors.push(`${file}: ${constant} is ${JSON.stringify(actual)}, shared contracts v1.json pins ${JSON.stringify(expected)}`);
    }
  }

  // Verify devmap-serve TOOLS matches devmap-tools.json upstream_tools
  const mcpPath = path.join(root, "rust", "devmap-serve", "src", "mcp.rs");
  if (!existsSync(mcpPath)) {
    errors.push(`missing ${mcpPath}`);
  } else {
    const mcpSrc = readFileSync(mcpPath, "utf8");
    const block = /const TOOLS: &\[ToolDef\] = &\[([\s\S]*?)\n\];/.exec(mcpSrc);
    if (!block) {
      errors.push("rust/devmap-serve/src/mcp.rs: TOOLS table not found");
    } else {
      const actualTools = [...block[1].matchAll(/name:\s*"([^"]+)"/g)].map((m) => m[1]);
      const toolsDoc = readDevmapTools(pkgDir);
      const expectedTools = toolsDoc.upstream_tools ?? [];
      if (JSON.stringify(actualTools) !== JSON.stringify(expectedTools)) {
        errors.push(`rust/devmap-serve/src/mcp.rs TOOLS (${actualTools.length}) differs from packages/shared-contracts/devmap-tools.json upstream_tools (${expectedTools.length})`);
      }
    }
  }

  return {
    ok: errors.length === 0,
    version: manifestResult.version,
    digest: manifestResult.digest,
    errors,
  };
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const json = process.argv.includes("--json");
  const res = checkContracts();
  if (json) {
    process.stdout.write(`${JSON.stringify(res, null, 2)}\n`);
  } else if (res.ok) {
    console.log(`OK: @bharathvbcr/shared-contracts@${res.version} (${res.digest.slice(0, 12)}) verified`);
  } else {
    console.error(`FAIL: shared contracts check failed (${res.errors.length} error(s)):`);
    for (const err of res.errors) console.error(`  - ${err}`);
  }
  process.exit(res.ok ? 0 : 1);
}
