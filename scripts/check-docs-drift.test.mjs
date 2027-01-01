import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import path from "node:path";
import { describe, it } from "node:test";
import {
  CHECKED_CLAIM_DOCS,
  DEFAULT_REPO_ROOT,
  checkDocsDrift,
  checkDocumentClaims,
  countCoreMcpTools,
  countMcpTools,
  findBrokenLocalLinksInDoc,
  readSchemaVersions,
} from "./check-docs-drift.mjs";

describe("check-docs-drift", () => {
  it("reads live schema versions and MCP tool count from canonical sources", () => {
    const schemas = readSchemaVersions(DEFAULT_REPO_ROOT);
    assert.ok(schemas.devmapStoreCurrent >= schemas.devmapStoreMinReader);
    assert.ok(schemas.dcStoreSchema > 0);
    assert.ok(schemas.workbenchSchema > 0);

    const mcpToolCount = countMcpTools(DEFAULT_REPO_ROOT);
    assert.ok(mcpToolCount >= 20, `expected >= 20 MCP tools, got ${mcpToolCount}`);
  });

  it("passes against the live DevCouncil repository", () => {
    const result = checkDocsDrift(DEFAULT_REPO_ROOT);
    assert.deepEqual(result.failures, []);
    assert.ok(result.docsChecked > 10);
    assert.ok(result.linksChecked > 50);
  });

  it("fails when a doc reports a stale schema version", () => {
    const schemas = readSchemaVersions(DEFAULT_REPO_ROOT);
    const mcpToolCount = countMcpTools(DEFAULT_REPO_ROOT);
    const staleStack = readFileSync(path.join(DEFAULT_REPO_ROOT, "docs/STACK.md"), "utf8").replace(
      `\`WORKBENCH_SCHEMA\` ${schemas.workbenchSchema}`,
      `\`WORKBENCH_SCHEMA\` ${schemas.workbenchSchema - 1}`,
    );
    const failures = checkDocumentClaims("docs/STACK.md", staleStack, { schemas, mcpToolCount });
    assert.equal(failures.length, 1);
    assert.match(failures[0], /docs\/STACK\.md.*WORKBENCH_SCHEMA/);
  });

  it("fails when a doc reports a wrong MCP tool count", () => {
    const schemas = readSchemaVersions(DEFAULT_REPO_ROOT);
    const mcpToolCount = countMcpTools(DEFAULT_REPO_ROOT);
    const staleArch = readFileSync(
      path.join(DEFAULT_REPO_ROOT, "docs/architecture.md"),
      "utf8",
    ).replace(`${mcpToolCount} Read-Only MCP Tools`, `${mcpToolCount - 3} Read-Only MCP Tools`);
    const failures = checkDocumentClaims("docs/architecture.md", staleArch, {
      schemas,
      mcpToolCount,
    });
    assert.equal(failures.length, 1);
    assert.match(failures[0], /docs\/architecture\.md.*Read-Only MCP Tools/);
  });

  it("fails when cli-reference.md claims the Go Codex adapter is comment-only", () => {
    const schemas = readSchemaVersions(DEFAULT_REPO_ROOT);
    const mcpToolCount = countMcpTools(DEFAULT_REPO_ROOT);
    const staleCli =
      readFileSync(path.join(DEFAULT_REPO_ROOT, "docs/cli-reference.md"), "utf8") +
      "\nThe Go Codex adapter remains comment-only.\n";
    const failures = checkDocumentClaims("docs/cli-reference.md", staleCli, {
      schemas,
      mcpToolCount,
    });
    assert.equal(failures.length, 1);
    assert.match(failures[0], /docs\/cli-reference\.md.*comment-only/);
  });

  it("fails when a doc contains a broken local Markdown link and ignores sibling-repo links", () => {
    const sample = [
      "Valid: [index](README.md)",
      "External: [site](https://example.com/nope)",
      "Inline code example: `[x](nonexistent/example.go)`",
      "Sibling repo: [Manvi](../../Manvi/docs/PHILOSOPHY.md)",
      "Broken: [missing](does-not-exist-anywhere.md)",
    ].join("\n");
    const { checked, broken } = findBrokenLocalLinksInDoc(
      "docs/project-status.md",
      sample,
      DEFAULT_REPO_ROOT,
    );
    assert.equal(checked, 2);
    assert.deepEqual(broken, [
      'docs/project-status.md: broken local link "does-not-exist-anywhere.md"',
    ]);
  });

  it("checks all target DevCouncil docs including docs/parity/devmap.json", () => {
    assert.deepEqual(CHECKED_CLAIM_DOCS, [
      "docs/STACK.md",
      "docs/project-status.md",
      "docs/architecture.md",
      "docs/cli-reference.md",
      "docs/parity/devmap.json",
    ]);
  });

  it("fails when docs/parity/devmap.json reports a drifted DevMap MCP tool count or store schema", () => {
    const schemas = readSchemaVersions(DEFAULT_REPO_ROOT);
    const mcpToolCount = countMcpTools(DEFAULT_REPO_ROOT);
    const sampleMatrix = JSON.stringify(
      {
        schema_version: 4,
        updated_date: "2026-12-21",
        tools: [{ id: "devmap", name: "DevMap", category: "internal" }],
        dimensions: [],
        cells: [
          {
            tool_id: "devmap",
            dimension_id: "mcp_tool_coverage",
            status: "verified",
            summary: `${mcpToolCount - 4} native MCP tools served via devmap mcp over stdio`,
          },
          {
            tool_id: "devmap",
            dimension_id: "index_build_incremental_time",
            status: "verified",
            summary: `2.50 s cold on DevCouncil (schema ${schemas.devmapStoreCurrent - 16}, min of 3)`,
          },
        ],
      },
      null,
      2,
    );
    const failures = checkDocumentClaims("docs/parity/devmap.json", sampleMatrix, {
      schemas,
      mcpToolCount,
    });
    assert.ok(
      failures.some((f) => f.includes("docs/parity/devmap.json") && f.includes("MCP tools")),
      `expected MCP tool drift failure, got: ${failures.join("; ")}`,
    );
    assert.ok(
      failures.some((f) => f.includes("docs/parity/devmap.json") && f.includes("schema")),
      `expected store schema drift failure, got: ${failures.join("; ")}`,
    );
  });

  it("counts the tools served by default as the generated reference does", () => {
    const reference = readFileSync(path.join(DEFAULT_REPO_ROOT, "docs", "cli-reference.md"), "utf8");
    const counts = /\*\*(\d+)\*\* tools total; \*\*(\d+)\*\* in `DEVMAP_MCP_TOOLS=core`/.exec(reference);
    assert.ok(counts, "docs/cli-reference.md names both counts");
    assert.equal(countMcpTools(DEFAULT_REPO_ROOT), Number(counts[1]));
    assert.equal(countCoreMcpTools(DEFAULT_REPO_ROOT), Number(counts[2]));
  });
});
