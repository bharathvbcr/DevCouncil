import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";

import {
  REPO_ROOT,
  loadRegistry,
  renderDocsForRoot,
  replaceMarkedSection,
} from "./gen-docs.mjs";

function copyFixtureTree(root) {
  const relFiles = [
    "backend/go_orchestrator/cmd/devcouncil/main.go",
    "backend/go_orchestrator/dc/toolspecs.go",
    "rust/devmap-cli/src/cli.rs",
    "rust/devmap-serve/src/mcp.rs",
    "rust/devmap-store/src/schema.rs",
    "rust/devmap-extract/src/cache.rs",
    "docs/cli-reference.md",
    "docs/hero-loop.md",
    "docs/project-status.md",
    "docs/devmap/README.md",
  ];
  for (const rel of relFiles) {
    const src = path.join(REPO_ROOT, rel);
    const dst = path.join(root, rel);
    fs.mkdirSync(path.dirname(dst), { recursive: true });
    fs.copyFileSync(src, dst);
  }
}

test("committed DevCouncil docs match live code registries deterministically", () => {
  const first = renderDocsForRoot(REPO_ROOT);
  const second = renderDocsForRoot(REPO_ROOT);

  assert.equal(first.results.length, 4);
  for (let i = 0; i < first.results.length; i++) {
    assert.equal(
      first.results[i].changed,
      false,
      `${first.results[i].relPath} drifted from generator output; run npm run gen:docs`,
    );
    assert.equal(
      first.results[i].updated,
      second.results[i].updated,
      `${first.results[i].relPath} render is not deterministic`,
    );
  }

  const schemaManifest = JSON.parse(
    fs.readFileSync(path.join(REPO_ROOT, "protocols/schema-versions/v1.json"), "utf8"),
  );
  const toolsManifest = JSON.parse(
    fs.readFileSync(path.join(REPO_ROOT, "protocols/devmap/tools.v1.json"), "utf8"),
  );
  const reg = loadRegistry(REPO_ROOT);
  assert.equal(reg.goSubcommands.length, 29);
  assert.equal(reg.goToolSpecs.length, 9);
  assert.equal(reg.devmapCommands.length, 63);
  assert.equal(reg.devmapMcpTools.length, toolsManifest.tools.length);
  assert.equal(reg.schemas.storeSchema, schemaManifest.devmap_store.current_schema_version);

  const cliRef = first.results.find((r) => r.relPath === "docs/cli-reference.md").updated;
  assert.match(cliRef, /`devcouncil pr-gate`/);
  assert.match(cliRef, /`devcouncil_policy_check_command`/);
  assert.match(cliRef, /`devmap_arch_check`/);
  assert.match(cliRef, /`devmap_workspace_clones`/);
  assert.match(cliRef, /`devmap_workspace_dead`/);
  assert.match(cliRef, /`devmap arch-check`/);
  assert.match(cliRef, /`devmap breaking-check`/);

  const devmapReadme = first.results.find((r) => r.relPath === "docs/devmap/README.md").updated;
  assert.match(devmapReadme, new RegExp(`Schema ${reg.schemas.storeSchema}:`));
  assert.match(
    devmapReadme,
    new RegExp(`${reg.devmapMcpTools.length}-Tool Repository-Aware Stdio MCP`),
  );
});

test("adding a dummy tool to TOOLS surfaces in generator diff", () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "dc-gendocs-tool-"));
  try {
    copyFixtureTree(tmp);
    const mcpPath = path.join(tmp, "rust/devmap-serve/src/mcp.rs");
    const mcpSrc = fs.readFileSync(mcpPath, "utf8");
    const mutated = mcpSrc.replace(
      '    ToolDef {\n        name: "devmap_workspace_dead",',
      '    ToolDef {\n        name: "devmap_dummy_probe",\n        cmd: "dummy_probe",\n        narrowing_params: &["limit"],\n        budget_note: None,\n        category: ToolCategory::Workspace,\n        blurb: "dummy",\n    },\n    ToolDef {\n        name: "devmap_workspace_dead",',
    );
    assert.notEqual(mutated, mcpSrc, "expected TOOLS anchor to match");
    fs.writeFileSync(mcpPath, mutated, "utf8");

    const { results } = renderDocsForRoot(tmp);
    const changedPaths = results.filter((r) => r.changed).map((r) => r.relPath).sort();
    assert.deepEqual(changedPaths, [
      "docs/cli-reference.md",
      "docs/devmap/README.md",
      "docs/project-status.md",
    ]);
    const cliRef = results.find((r) => r.relPath === "docs/cli-reference.md").updated;
    assert.match(cliRef, /`devmap_dummy_probe`/);
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test("adding a dummy subcommand to Cli surfaces in generator diff", () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "dc-gendocs-cli-"));
  try {
    copyFixtureTree(tmp);
    const cliPath = path.join(tmp, "rust/devmap-cli/src/cli.rs");
    const cliSrc = fs.readFileSync(cliPath, "utf8");
    const mutated = cliSrc.replace(
      "    Version(commands::version::Args),",
      "    /// Dummy synthetic subcommand for drift test.\n    DummyCheck(commands::version::Args),\n    Version(commands::version::Args),",
    );
    assert.notEqual(mutated, cliSrc, "expected Commands::Version anchor to match");
    fs.writeFileSync(cliPath, mutated, "utf8");

    const { results } = renderDocsForRoot(tmp);
    const changedPaths = results.filter((r) => r.changed).map((r) => r.relPath).sort();
    assert.deepEqual(changedPaths, [
      "docs/cli-reference.md",
      "docs/devmap/README.md",
      "docs/project-status.md",
    ]);
    const cliRef = results.find((r) => r.relPath === "docs/cli-reference.md").updated;
    assert.match(cliRef, /`devmap dummy-check`/);
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test("replaceMarkedSection throws when marker is absent", () => {
  assert.throws(() => replaceMarkedSection("# no markers\n", "missing", "body"), /Missing marker/);
});
